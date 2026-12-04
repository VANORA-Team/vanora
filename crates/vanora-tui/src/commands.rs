//! Slash-command handling shared by the TUI: image, theme, plan, goal, session,
//! clipboard, settings, scoped-model, durable-task, model, thinking, agent, and
//! queue commands, plus the helpers those handlers rely on.

use crate::*;

pub(crate) fn handle_tui_image_command(app: &mut App, prompt: &str) -> bool {
    let trimmed = prompt.trim();
    let Some(argument) = trimmed.strip_prefix("/image") else {
        return false;
    };
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return false;
    }
    let argument = argument.trim();
    if argument.eq_ignore_ascii_case("clear") {
        let removed = app.pending_images.len();
        app.pending_images.clear();
        app.pending_image_source_bytes = 0;
        app.status = if removed == 0 {
            "No pending images to clear".to_owned()
        } else {
            format!("Cleared {removed} pending image(s)")
        };
    } else if argument.is_empty() || argument.eq_ignore_ascii_case("help") {
        app.status = "Use /image <path> to attach an image for the next prompt; /image clear removes attachments".to_owned();
    } else if app.pending_images.len() >= MAX_PROMPT_IMAGES {
        app.status = format!("At most {MAX_PROMPT_IMAGES} images can be attached to one prompt");
    } else {
        match load_prompt_image(argument) {
            Ok((image, name, source_bytes)) => {
                let total_source_bytes =
                    app.pending_image_source_bytes.saturating_add(source_bytes);
                if total_source_bytes > MAX_PROMPT_IMAGE_SOURCE_BYTES {
                    app.status = format!(
                        "Attached images exceed the {} MiB combined source limit",
                        MAX_PROMPT_IMAGE_SOURCE_BYTES / (1024 * 1024)
                    );
                } else {
                    app.pending_images.push(image);
                    app.pending_image_source_bytes = total_source_bytes;
                    app.status = format!(
                        "Attached {name} · {} image(s) ready for the next prompt",
                        app.pending_images.len()
                    );
                }
            }
            Err(error) => {
                let message = format!("{error:#}");
                app.status = format!(
                    "Could not attach image: {}",
                    sanitize_terminal_text(&message)
                );
            }
        }
    }
    app.clear_prompt_text();
    app.cursor = 0;
    app.reset_prompt_undo_after_submit();
    true
}

pub(crate) enum ThemeCommand {
    Show,
    Open,
    Reload,
    Set(String),
}

pub(crate) fn parse_tui_theme_command(
    prompt: &str,
) -> Option<std::result::Result<ThemeCommand, String>> {
    let trimmed = prompt.trim();
    let argument = trimmed.strip_prefix("/theme")?;
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let argument = argument.trim();
    if argument.is_empty() {
        return Some(Ok(ThemeCommand::Open));
    }
    if argument.eq_ignore_ascii_case("current") {
        return Some(Ok(ThemeCommand::Show));
    }
    if argument.eq_ignore_ascii_case("reload") {
        return Some(Ok(ThemeCommand::Reload));
    }
    if argument.eq_ignore_ascii_case("help") {
        return Some(Err(
            "Use /theme to choose a theme, /theme <name> to set one, or /theme reload to rescan files"
                .to_owned(),
        ));
    }
    Some(Ok(ThemeCommand::Set(argument.to_owned())))
}

pub(crate) fn clear_submitted_command(app: &mut App, command: &str) {
    if app.prompt_matches(command) {
        app.clear_prompt_text();
        app.cursor = 0;
        app.exit_prompt_history_browsing();
        app.reset_prompt_undo_after_submit();
    }
}

pub(crate) fn parse_bash_prompt(
    prompt: &str,
) -> Option<std::result::Result<(String, bool), String>> {
    let (command, exclude_from_context) = if let Some(command) = prompt.strip_prefix("!!") {
        (command, true)
    } else {
        let command = prompt.strip_prefix('!')?;
        (command, false)
    };
    let command = command.trim();
    if command.is_empty() {
        return Some(Err("Type a command after ! or !!".to_owned()));
    }
    Some(Ok((command.to_owned(), exclude_from_context)))
}

fn parse_tui_plan_command(prompt: &str) -> Option<std::result::Result<serde_json::Value, String>> {
    let trimmed = prompt.trim();
    let argument = trimmed.strip_prefix("/plan")?;
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let argument = argument.trim();
    let input = if argument.is_empty() || argument.eq_ignore_ascii_case("status") {
        json!({"action": "status"})
    } else if argument.eq_ignore_ascii_case("on")
        || argument.eq_ignore_ascii_case("enter")
        || argument.eq_ignore_ascii_case("start")
    {
        json!({"action": "on"})
    } else if argument.eq_ignore_ascii_case("off")
        || argument.eq_ignore_ascii_case("exit")
        || argument.eq_ignore_ascii_case("stop")
    {
        json!({"action": "off"})
    } else if let Some(plan) = argument.strip_prefix("set ") {
        let plan = plan.trim();
        if plan.is_empty() {
            return Some(Err("Usage: /plan [on|off|status|set <plan>]".to_owned()));
        }
        json!({"action": "set", "plan": plan})
    } else {
        json!({"action": "on", "plan": argument})
    };
    Some(Ok(input))
}

pub(crate) fn handle_tui_plan_command(
    app: &mut App,
    setting_tx: Option<&mpsc::UnboundedSender<SessionSettingRequest>>,
    prompt: &str,
) -> bool {
    let Some(parsed) = parse_tui_plan_command(prompt) else {
        return false;
    };
    let input = match parsed {
        Ok(input) => input,
        Err(message) => {
            app.status = message;
            clear_submitted_command(app, prompt);
            return true;
        }
    };
    if app.is_view_only() {
        app.status = "View-only guest · plan changes are disabled".to_owned();
        clear_submitted_command(app, prompt);
        return true;
    }
    if app.state != RunState::Editing || app.current_interaction().is_some() {
        app.status =
            "Plan changes are available after the current turn and interaction settle".to_owned();
        clear_submitted_command(app, prompt);
        return true;
    }
    let Some(setting_tx) = setting_tx else {
        app.status = "Plan changes are unavailable in this tab".to_owned();
        clear_submitted_command(app, prompt);
        return true;
    };
    let status = if input["action"] == "status" {
        "Checking plan mode…".to_owned()
    } else {
        "Updating plan mode…".to_owned()
    };
    match setting_tx.send(SessionSettingRequest::Plan(input)) {
        Ok(()) => app.status = status,
        Err(_) => {
            app.status =
                "Plan changes are unavailable; the session worker is not running".to_owned()
        }
    }
    clear_submitted_command(app, prompt);
    true
}

fn parse_tui_permissions_command(prompt: &str) -> Option<std::result::Result<(), String>> {
    let trimmed = prompt.trim();
    let argument = trimmed.strip_prefix("/permissions")?;
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    if argument.trim().is_empty() {
        Some(Ok(()))
    } else {
        Some(Err(
            "Use /permissions to choose ask-for-approval, approve-for-me, full-access, or read-only"
                .to_owned(),
        ))
    }
}

pub(crate) fn handle_tui_permissions_command(
    app: &mut App,
    setting_tx: Option<&mpsc::UnboundedSender<SessionSettingRequest>>,
    prompt: &str,
) -> bool {
    let Some(parsed) = parse_tui_permissions_command(prompt) else {
        return false;
    };
    if let Err(message) = parsed {
        app.status = message;
        clear_submitted_command(app, prompt);
        return true;
    }
    if matches!(app.remote_access, Some(RemoteAccess::Grant { .. })) {
        app.status = "Permission changes require a host or paired device connection".to_owned();
        clear_submitted_command(app, prompt);
        return true;
    }
    let selected = app
        .permission_preset
        .and_then(|preset| {
            PermissionPreset::ALL
                .iter()
                .position(|candidate| *candidate == preset)
        })
        .unwrap_or(0);
    app.permission_preset_picker = Some(PermissionPresetPicker {
        selected,
        setting_tx: setting_tx.cloned(),
    });
    app.status = "Permissions · ↑/↓ select · Enter apply · Esc close".to_owned();
    clear_submitted_command(app, prompt);
    true
}

pub(crate) fn parse_tui_todos_command(prompt: &str) -> Option<std::result::Result<(), String>> {
    let trimmed = prompt.trim();
    let argument = trimmed.strip_prefix("/todos")?;
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    if argument.trim().is_empty() {
        Some(Ok(()))
    } else {
        Some(Err("Use /todos to view the current TODO list".to_owned()))
    }
}

pub(crate) fn handle_tui_todos_command(app: &mut App, prompt: &str) -> bool {
    let Some(parsed) = parse_tui_todos_command(prompt) else {
        return false;
    };
    match parsed {
        Ok(()) => {
            app.show_todos = true;
            app.todos_scroll_from_bottom = 0;
            app.show_info_page = false;
            app.status = "TODO list · ↑/↓ scroll · PgUp/PgDn page · Esc close".to_owned();
        }
        Err(message) => app.status = message,
    }
    clear_submitted_command(app, prompt);
    true
}

/// `/btw <question>` asks a side question about the conversation and answers it in a card above
/// the editor, while the agent keeps working; neither the question nor the answer joins the
/// conversation. `/btw` alone lists the earlier questions to reopen one, and with none yet leaves
/// the dispatcher to say what the command takes.
pub(crate) fn handle_tui_btw_command(
    app: &mut App,
    tab_id: usize,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    prompt: &str,
    argument: &str,
) -> bool {
    let question = argument.trim();
    if question.is_empty() {
        if !app.open_side_question_picker() {
            return false;
        }
        app.status = format!(
            "Side questions · {} asked · Enter reopens one",
            app.side_questions.len()
        );
        clear_submitted_command(app, prompt);
        return true;
    }
    app.status = match ask_side_question(app, tab_id, setting_tx, event_tx, question) {
        Ok(()) => "Side question · Esc close".to_owned(),
        Err(reason) => reason.to_owned(),
    };
    clear_submitted_command(app, prompt);
    true
}

pub(crate) fn handle_tui_sidebar_command(tab: &mut Tab, prompt: &str, argument: &str) -> bool {
    let argument = argument.trim();
    let app = &mut tab.app;
    if argument.eq_ignore_ascii_case("close") {
        app.blur_agents();
        app.sidebar_forced = false;
        app.sidebar_dismissed = true;
        app.status = "Closed the agents sidebar".to_owned();
    } else if argument.is_empty() {
        app.show_team = false;
        app.show_todos = false;
        app.show_info_page = false;
        if let Some(Action::Subagent(request)) = app.focus_agents() {
            crate::run::send_subagent_request(tab, request);
        }
    } else {
        app.status = "Usage: /sidebar or /sidebar close".to_owned();
    }
    clear_submitted_command(&mut tab.app, prompt);
    true
}

pub(crate) fn handle_tui_team_command(
    app: &mut App,
    setting_tx: Option<&mpsc::UnboundedSender<SessionSettingRequest>>,
    prompt: &str,
    argument: &str,
) -> bool {
    let argument = argument.trim();
    let (verb, rest) = argument
        .split_once(char::is_whitespace)
        .unwrap_or((argument, ""));
    if verb.eq_ignore_ascii_case("stop") {
        let target = rest.trim();
        if target.is_empty() {
            app.status = "Usage: /team stop <session>".to_owned();
        } else if let Some(tx) = setting_tx {
            let _ = tx.send(SessionSettingRequest::TeamMessage {
                session: target.to_owned(),
                message: "stop requested from /team".to_owned(),
                mode: "stop".to_owned(),
            });
            app.status = format!("Stop requested for {target}.");
        } else {
            app.status = "Team control is unavailable in this view.".to_owned();
        }
    } else if verb.eq_ignore_ascii_case("message") {
        let message = rest.trim_start();
        let Some((target, text)) = message.split_once(char::is_whitespace) else {
            app.status = "Usage: /team message <session> <text>".to_owned();
            clear_submitted_command(app, prompt);
            return true;
        };
        let target = target.trim();
        let text = text.trim();
        if target.is_empty() || text.is_empty() {
            app.status = "Usage: /team message <session> <text>".to_owned();
        } else if let Some(tx) = setting_tx {
            let _ = tx.send(SessionSettingRequest::TeamMessage {
                session: target.to_owned(),
                message: text.to_owned(),
                mode: "follow_up".to_owned(),
            });
            app.status = format!("Queued a message for {target}.");
        } else {
            app.status = "Team messaging is unavailable in this view.".to_owned();
        }
    } else if verb.eq_ignore_ascii_case("join") || verb.eq_ignore_ascii_case("leave") {
        // A session is in no team until it joins one: its workspace's, or a team it names, which
        // sessions in other workspaces can join too. A local tab joins through the session's own
        // handle on its team; a remote one asks its Core, which answers with the team.
        let join = verb.eq_ignore_ascii_case("join");
        let team = rest.trim();
        let Some(control) = app.subagent_control.clone() else {
            let request = if join {
                SessionSettingRequest::TeamJoin {
                    team: (!team.is_empty()).then(|| team.to_owned()),
                }
            } else {
                SessionSettingRequest::TeamLeave
            };
            let sent = setting_tx.is_some_and(|tx| tx.send(request).is_ok());
            app.status = match (sent, join) {
                (true, true) => "Joining the team…".to_owned(),
                (true, false) => "Leaving the team…".to_owned(),
                (false, _) => "Team control is unavailable in this view.".to_owned(),
            };
            clear_submitted_command(app, prompt);
            return true;
        };
        if join {
            match control.join_team((!team.is_empty()).then_some(team)) {
                Ok(team) => {
                    app.status = sanitize_terminal_text(&format!(
                        "Joined team {team} · its other sessions show in the sidebar (Ctrl+B)"
                    ));
                }
                Err(error) => {
                    app.status =
                        sanitize_terminal_text(&format!("Could not join a team: {error:#}"));
                }
            }
        } else {
            app.status = match control.leave_team() {
                Ok(Some(team)) => sanitize_terminal_text(&format!("Left team {team}")),
                Ok(None) => "This session is in no team".to_owned(),
                Err(error) => sanitize_terminal_text(&format!("Could not leave: {error:#}")),
            };
        }
        app.team_stale = true;
    } else if argument.eq_ignore_ascii_case("close") {
        app.show_team = false;
        app.team_scroll_from_bottom = 0;
        app.status = "Closed team view".to_owned();
    } else if argument.is_empty() {
        app.show_team = true;
        app.show_todos = false;
        app.show_info_page = false;
        app.team_scroll_from_bottom = 0;
        app.status = "Team · ↑/↓ scroll · Esc close".to_owned();
        if let Some(tx) = setting_tx {
            let _ = tx.send(SessionSettingRequest::Team);
        }
    } else {
        app.status = "Usage: /team [join [name] | leave | message <session> <text> | stop <session> | close]"
            .to_owned();
    }
    clear_submitted_command(app, prompt);
    true
}

pub(crate) struct GoalEditor {
    pub(crate) goal_id: u64,
    pub(crate) text: LineEditor,
}

pub(crate) struct GoalConfirmation {
    pub(crate) goal_id: u64,
    pub(crate) action: GoalConfirmationAction,
    pub(crate) selected: usize,
}

pub(crate) enum GoalConfirmationAction {
    Replace { draft: GoalDraft },
    Resume,
}

pub(crate) struct GoalDraft {
    pub(crate) objective: String,
    pub(crate) images: Vec<RawImageContent>,
}

impl GoalDraft {
    fn new(app: &App, objective: String) -> Self {
        Self {
            objective,
            images: app.pending_images.clone(),
        }
    }

    fn request(&self, action: &str) -> Value {
        let mut input = serde_json::json!({"action": action, "objective": self.objective});
        if !self.images.is_empty() {
            input["images"] = Value::Array(
                self.images
                    .iter()
                    .map(RawImageContent::to_rpc_value)
                    .collect(),
            );
        }
        input
    }
}

pub(crate) fn confirm_goal(
    app: &mut App,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
) {
    let Some(confirmation) = app.goal_confirmation.take() else {
        return;
    };
    if app.goal_state.current().map(|goal| goal.id) != Some(confirmation.goal_id) {
        app.status = "The goal changed. Open /goal to review it.".to_owned();
        return;
    }
    match confirmation.action {
        GoalConfirmationAction::Replace { draft } => {
            submit_goal_draft(
                app,
                setting_tx,
                draft,
                "replace",
                Some(confirmation.goal_id),
            );
        }
        GoalConfirmationAction::Resume => {
            request_goal_change(
                app,
                Some(setting_tx),
                serde_json::json!({ "action": "resume","expected_goal_id":confirmation.goal_id }),
                "Resuming goal…",
            );
        }
    }
}

fn submit_goal_draft(
    app: &mut App,
    tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    draft: GoalDraft,
    action: &str,
    expected_id: Option<u64>,
) {
    let mut input = draft.request(action);
    if let Some(id) = expected_id {
        input["expected_goal_id"] = id.into();
    }
    if request_goal_change(app, Some(tx), input, "Saving goal…") {
        app.goal_creation_request = Some(draft);
    }
}

pub(crate) fn save_goal_edit(
    app: &mut App,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
) {
    let Some(editor) = &app.goal_editor else {
        return;
    };
    if app.goal_edit_request.is_some() {
        return;
    }
    let id = editor.goal_id;
    let objective = editor.text.query.trim();
    if objective.is_empty() {
        app.status = "Enter a goal objective".to_owned();
        return;
    }
    let input = serde_json::json!({"action":"edit","expected_goal_id":editor.goal_id,"objective":objective});
    if request_goal_change(app, Some(setting_tx), input, "Updating goal…") {
        app.goal_edit_request = Some(id);
    }
}

pub(crate) fn open_goal_editor(app: &mut App, id: u64, objective: String) {
    app.goal_editor = Some(GoalEditor {
        goal_id: id,
        text: LineEditor::at_end(objective),
    });
    app.cancel_prompt_autocomplete();
    app.status = "Edit goal · Enter save · Esc cancel".to_owned();
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TuiGoalCommand {
    Show,
    Set(String),
    Edit,
    Pause,
    Resume,
    Clear,
}

pub(crate) fn parse_tui_goal_command(prompt: &str) -> Option<TuiGoalCommand> {
    let prompt = prompt.trim();
    let (command, start) = crate::slash_commands::slash_input(prompt)?;
    if command != "goal" {
        return None;
    }
    let argument = prompt[start..].trim();
    Some(if argument.is_empty() {
        TuiGoalCommand::Show
    } else if argument.eq_ignore_ascii_case("edit") {
        TuiGoalCommand::Edit
    } else if argument.eq_ignore_ascii_case("clear") {
        TuiGoalCommand::Clear
    } else if argument.eq_ignore_ascii_case("pause") {
        TuiGoalCommand::Pause
    } else if argument.eq_ignore_ascii_case("resume") {
        TuiGoalCommand::Resume
    } else {
        TuiGoalCommand::Set(argument.to_owned())
    })
}

fn goal_change_sender<'a>(
    app: &mut App,
    setting_tx: Option<&'a mpsc::UnboundedSender<SessionSettingRequest>>,
) -> Option<&'a mpsc::UnboundedSender<SessionSettingRequest>> {
    if app.is_view_only() {
        app.status = "View-only guest · goal changes are disabled".to_owned();
        return None;
    }
    if app.current_interaction().is_some() || app.state == RunState::AwaitingInteraction {
        app.status = "Answer the pending interaction before changing the goal".to_owned();
        return None;
    }
    if !matches!(app.state, RunState::Editing | RunState::Running) {
        app.status = "Goal changes are available when the session is ready or running".to_owned();
        return None;
    }
    if setting_tx.is_some_and(mpsc::UnboundedSender::is_closed) {
        app.status = "The session worker is not running".to_owned();
        return None;
    }
    if setting_tx.is_none() {
        app.status = "Goal changes are unavailable in this tab".to_owned();
    }
    setting_tx
}

fn request_goal_change(
    app: &mut App,
    setting_tx: Option<&mpsc::UnboundedSender<SessionSettingRequest>>,
    input: serde_json::Value,
    pending_status: &str,
) -> bool {
    let Some(setting_tx) = goal_change_sender(app, setting_tx) else {
        return false;
    };
    match setting_tx.send(SessionSettingRequest::Goal(input)) {
        Ok(()) => {
            app.status = pending_status.to_owned();
            true
        }
        Err(_) => {
            app.status =
                "Goal changes are unavailable; the session worker is not running".to_owned();
            false
        }
    }
}

pub(crate) fn handle_tui_goal_command(
    app: &mut App,
    setting_tx: Option<&mpsc::UnboundedSender<SessionSettingRequest>>,
    prompt: &str,
) -> bool {
    let Some(mut command) = parse_tui_goal_command(prompt) else {
        return false;
    };
    if !matches!(command, TuiGoalCommand::Set(_))
        && !app.prompt_pastes.is_empty()
        && matches!(
            parse_tui_goal_command(&app.prompt),
            Some(TuiGoalCommand::Set(_))
        )
        && app.prompt_matches(prompt)
        && let Some(("goal", start)) = crate::slash_commands::slash_input(prompt)
    {
        // A folded paste is part of the objective even when its expanded text is a control word.
        command = TuiGoalCommand::Set(prompt[start..].trim().to_owned());
    }
    if !matches!(command, TuiGoalCommand::Set(_)) && app.prompt_matches(prompt) {
        app.pending_images.clear();
        app.pending_image_source_bytes = 0;
    }
    match command {
        TuiGoalCommand::Show => {
            let summary = widgets::progress::goal_summary(app);
            app.append_transcript_notice("text", summary);
            app.status = "Goal summary".to_owned();
        }
        TuiGoalCommand::Edit => {
            let Some(goal) = app.goal_state.current() else {
                app.status = "Create a goal before editing it.".to_owned();
                app.append_transcript_notice(
                    "dim",
                    "No goal to edit. Start one with /goal <objective>.".to_owned(),
                );
                clear_submitted_command(app, prompt);
                return true;
            };
            let id = goal.id;
            let title = goal.title.clone();
            let file_backed = goal.objective_file.is_some();
            if app.goal_edit_request.is_some() {
                app.status = "Saving the previous goal edit…".to_owned();
                clear_submitted_command(app, prompt);
                return true;
            }
            if goal_change_sender(app, setting_tx).is_some() {
                if file_backed {
                    if app.goal_read_request == Some(id) {
                        app.loading_goal_objective = Some(id);
                        app.status = "Loading goal objective…".to_owned();
                    } else if request_goal_change(
                        app,
                        setting_tx,
                        serde_json::json!({"action":"read_objective","expected_goal_id":id}),
                        "Loading goal objective…",
                    ) {
                        app.goal_read_request = Some(id);
                        app.loading_goal_objective = Some(id);
                    }
                } else {
                    open_goal_editor(app, id, title);
                }
            }
        }
        TuiGoalCommand::Set(objective) => {
            let Some(tx) = goal_change_sender(app, setting_tx) else {
                return true;
            };
            if app.goal_creation_request.is_some() {
                app.status = "Saving goal…".to_owned();
                return true;
            }
            let draft = GoalDraft::new(app, objective);
            if let Some(goal) = app
                .goal_state
                .current()
                .filter(|goal| goal.status != GoalStatus::Completed)
            {
                app.goal_confirmation = Some(GoalConfirmation {
                    goal_id: goal.id,
                    action: GoalConfirmationAction::Replace { draft },
                    selected: 0,
                });
                app.status = "Confirm goal replacement".to_owned();
            } else {
                let expected_id = app.goal_state.current().map(|goal| goal.id);
                submit_goal_draft(app, tx, draft, "set", expected_id);
            }
            // Keep the original paste markers and attachments available until persistence succeeds.
            return true;
        }
        TuiGoalCommand::Pause | TuiGoalCommand::Resume | TuiGoalCommand::Clear => {
            let Some(goal) = app.goal_state.current() else {
                app.status = "No goal is currently set.".to_owned();
                app.append_transcript_notice("dim", app.status.clone());
                clear_submitted_command(app, prompt);
                return true;
            };
            let goal_id = goal.id;
            let (action, pending) = match command {
                TuiGoalCommand::Pause => ("pause", "Pausing goal…"),
                TuiGoalCommand::Resume => ("resume", "Resuming goal…"),
                _ => ("clear", "Clearing goal…"),
            };
            request_goal_change(
                app,
                setting_tx,
                serde_json::json!({ "action": action, "expected_goal_id": goal_id }),
                pending,
            );
        }
    }
    clear_submitted_command(app, prompt);
    true
}

/// `/import <path>`: load an exported session file into this project's store and resume it.
pub(crate) fn handle_tui_import_command(app: &mut App, store: &SessionStore, prompt: &str) -> bool {
    let trimmed = prompt.trim();
    let Some(argument) = trimmed.strip_prefix("/import") else {
        return false;
    };
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return false;
    }
    let path = argument.trim();
    if path.is_empty() {
        app.status = "Use /import <session-export.jsonl>".to_owned();
        clear_submitted_command(app, prompt);
        return true;
    }
    let imported = std::fs::File::open(path)
        .map_err(anyhow::Error::from)
        .and_then(|file| store.import_jsonl(file).map_err(anyhow::Error::from));
    match imported {
        Ok(snapshot) => {
            app.pending_resume_session = Some(SessionResumeTarget::Id(snapshot.id));
            app.status = format!("Imported session {}…", snapshot.id);
        }
        Err(error) => {
            app.status = format!(
                "Could not import session: {}",
                sanitize_terminal_text(&format!("{error:#}"))
            );
        }
    }
    clear_submitted_command(app, prompt);
    true
}

/// The status `/resume` shows until its session listing arrives.
const SESSION_PICKER_LOADING_STATUS: &str = "Loading sessions…";

/// Give a resume failure a visible message even while the editor owns the dock.
pub(crate) fn report_resume_error(app: &mut App, message: &str) {
    let message = sanitize_single_line(message);
    app.status = message.clone();
    app.set_flash(message, Duration::from_secs(4));
}

/// Open the `/resume` picker over `items`; an empty listing keeps the picker closed and says so.
pub(crate) fn open_session_picker(
    app: &mut App,
    items: Vec<SessionPickerItem>,
    current_dir: Option<PathBuf>,
    current_session: Option<SessionId>,
) {
    if items.is_empty() {
        report_resume_error(app, "No saved sessions found");
        return;
    }
    app.session_picker = Some(if let Some(access) = &app.remote_access {
        let mut picker = SessionPicker::new_remote(items, current_session);
        picker.can_manage = access.session_id().is_none();
        picker
    } else {
        SessionPicker::new(items, current_dir, current_session)
    });
    app.status = "Resume session".to_owned();
}

/// List sessions off the event loop: every session file is parsed, so the rows are built on the
/// blocking pool and delivered as [`UiEvent::SessionsLoaded`] for `request_id`.
fn request_session_picker(
    tab_id: usize,
    store: SessionStore,
    request_id: u64,
    current_dir: Option<PathBuf>,
    current_session: Option<SessionId>,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    let event_tx = event_tx.clone();
    tokio::spawn(async move {
        let listed = tokio::task::spawn_blocking(move || {
            store
                .list_sessions()
                .map(|summaries| {
                    summaries
                        .into_iter()
                        .filter(|summary| {
                            summary.last_message_at_ms.is_some()
                                || host_tasks::has_approved_origin(summary.id)
                        })
                        .map(|summary| SessionPickerItem {
                            id: summary.id,
                            name: session_title(
                                summary.display_name.clone(),
                                summary.first_message_preview,
                            ),
                            display_name: summary.display_name,
                            entries: summary.entry_count,
                            cwd: summary.cwd.map(PathBuf::from),
                            last_message_at_ms: summary.last_message_at_ms,
                            path: Some(store.session_path(summary.id)),
                            parent_session: summary.parent_session,
                        })
                        .collect::<Vec<_>>()
                })
                .map_err(|error| format!("{error:#}"))
        })
        .await;
        let result =
            listed.unwrap_or_else(|error| Err(format!("session listing task failed: {error}")));
        let _ = event_tx.send((
            tab_id,
            UiEvent::SessionsLoaded {
                request_id,
                current_dir,
                current_session,
                result,
            },
        ));
    });
}

/// Where `/resume` lists sessions from: this machine's store or a server.
pub(crate) enum ResumeListSource<'a> {
    Local(&'a SessionStore),
    Remote(&'a RemoteServerClient, Option<&'a str>),
}

pub(crate) fn handle_tui_resume_command(
    app: &mut App,
    tab_id: usize,
    source: ResumeListSource<'_>,
    current_dir: Option<PathBuf>,
    current_session: Option<SessionId>,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    prompt: &str,
) -> bool {
    let trimmed = prompt.trim();
    let Some(argument) = trimmed.strip_prefix("/resume") else {
        return false;
    };
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return false;
    }
    let argument = argument.trim();
    if !argument.is_empty() {
        app.pending_resume_session = Some(match argument.parse::<SessionId>() {
            Ok(id) => SessionResumeTarget::Id(id),
            Err(_) => SessionResumeTarget::Prefix(argument.to_owned()),
        });
        clear_submitted_command(app, prompt);
        return true;
    }
    app.session_picker_request_id = app.session_picker_request_id.wrapping_add(1).max(1);
    app.status = SESSION_PICKER_LOADING_STATUS.to_owned();
    match source {
        ResumeListSource::Local(store) => request_session_picker(
            tab_id,
            store.clone(),
            app.session_picker_request_id,
            current_dir,
            current_session,
            event_tx,
        ),
        ResumeListSource::Remote(client, workspace) => request_remote_session_picker(
            tab_id,
            client.clone(),
            workspace.map(str::to_owned),
            app.session_picker_request_id,
            current_session,
            event_tx,
        ),
    }
    clear_submitted_command(app, prompt);
    true
}

/// Lists the server's sessions for the `/resume` picker off the event loop.
fn request_remote_session_picker(
    tab_id: usize,
    client: RemoteServerClient,
    workspace: Option<String>,
    request_id: u64,
    current_session: Option<SessionId>,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    let event_tx = event_tx.clone();
    tokio::spawn(async move {
        let listed = match workspace.as_deref() {
            Some(path) => client.list_workspace_sessions(path).await,
            None => client.list_session_summaries().await,
        }
        .map(|items| {
            items
                .into_iter()
                .filter(|item| item.archived_at_ms.is_none())
                .filter_map(|item| {
                    item.session_id
                        .parse::<SessionId>()
                        .ok()
                        .filter(|id| {
                            item.last_message_at_ms.is_some()
                                || host_tasks::has_approved_origin(*id)
                        })
                        .map(|id| SessionPickerItem {
                            id,
                            name: session_title(
                                item.session_name.clone(),
                                item.first_message_preview,
                            ),
                            display_name: item.session_name,
                            entries: item.entry_count,
                            cwd: None,
                            last_message_at_ms: item.last_message_at_ms,
                            path: None,
                            parent_session: item.parent_session,
                        })
                })
                .collect::<Vec<_>>()
        })
        .map_err(|error| format!("{error:#}"));
        let _ = event_tx.send((
            tab_id,
            UiEvent::SessionsLoaded {
                request_id,
                current_dir: None,
                current_session,
                result: listed,
            },
        ));
    });
}

pub(crate) fn handle_tui_clone_command(tab: &mut Tab, prompt: &str) -> bool {
    let trimmed = prompt.trim();
    let Some(argument) = trimmed.strip_prefix("/clone") else {
        return false;
    };
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return false;
    }
    if !argument.trim().is_empty() {
        tab.app.status = "Use /clone without arguments".to_owned();
        clear_submitted_command(&mut tab.app, prompt);
        return true;
    }
    let Some(session_id) = tab.branch_source_id() else {
        tab.app.status = "This tab has no session to clone".to_owned();
        clear_submitted_command(&mut tab.app, prompt);
        return true;
    };
    tab.app.pending_branch = Some((session_id, BranchPoint::Current));
    tab.app.status = "Cloning session…".to_owned();
    clear_submitted_command(&mut tab.app, prompt);
    true
}

pub(crate) fn handle_tui_fork_command(
    tab: &mut Tab,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    prompt: &str,
) -> bool {
    let trimmed = prompt.trim();
    let Some(argument) = trimmed.strip_prefix("/fork") else {
        return false;
    };
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return false;
    }
    clear_submitted_command(&mut tab.app, prompt);
    if !argument.trim().is_empty() {
        tab.app.status = "Use /fork without arguments".to_owned();
        return true;
    }
    let Some(session_id) = tab.branch_source_id() else {
        tab.app.status = "This tab has no session to fork".to_owned();
        return true;
    };
    if tab
        .app
        .remote_access
        .as_ref()
        .is_some_and(|access| access.session_id().is_some())
    {
        tab.app.status = "Branching requires access to the Core host".to_owned();
        return true;
    }
    tab.app.status = "Loading fork points…".to_owned();
    if let Some(reader) = tab.session_reader.clone() {
        let tab_id = tab.id;
        let event_tx = event_tx.clone();
        tokio::spawn(async move {
            let messages =
                tokio::task::spawn_blocking(move || reader.load_fork_message_choices(true, false))
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|result| result)
                    .map_err(|error| format!("Could not load fork points: {error:#}"));
            let _ = event_tx.send((
                tab_id,
                UiEvent::ForkTargetsLoaded {
                    session_id,
                    messages,
                },
            ));
        });
    } else if tab
        .setting_tx
        .send(SessionSettingRequest::LoadForkTargets(session_id))
        .is_err()
    {
        tab.app.status = "Could not request fork points from the Core".to_owned();
    }
    true
}

pub(crate) fn install_fork_targets(
    app: &mut App,
    session_id: SessionId,
    messages: std::result::Result<Vec<vanora_protocol::ForkMessage>, String>,
) {
    let messages = match messages {
        Ok(messages) => messages,
        Err(error) => {
            app.status = error;
            return;
        }
    };
    let items: Vec<_> = messages
        .into_iter()
        .filter_map(|message| {
            let entry_id = message.entry_id.parse().ok()?;
            let text = if message.text.is_empty() {
                "(image message)"
            } else {
                &message.text
            };
            Some(BranchPickerItem {
                entry_id: Some(entry_id),
                row: BranchPickerRow::Fork(sanitize_terminal_text(text)),
            })
        })
        .collect();
    if items.is_empty() {
        app.status = "No user messages found".to_owned();
        return;
    }
    app.branch_picker = Some(BranchPicker {
        session_id,
        kind: BranchPickerKind::Fork,
        items,
        selected: 0,
        last_selected: None,
        tree: None,
    });
    app.follow_output();
    app.status = "Fork session".to_owned();
}

fn session_tree_payload_text(payload: &Value) -> String {
    if let Some(text) = payload.as_str() {
        return text.to_owned();
    }
    if let Some(text) = payload.get("text").and_then(Value::as_str) {
        return text.to_owned();
    }
    if let Some(text) = payload.get("content").and_then(Value::as_str) {
        return text.to_owned();
    }
    payload
        .get("replay")
        .and_then(|replay| replay.get("content"))
        .or_else(|| payload.get("content"))
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// One tool call found in an assistant message, kept so a tool-result row can print the call's
/// name and arguments the way pi's tree does.
#[derive(Clone, Debug, Default)]
pub(crate) struct TreeToolCall {
    pub(crate) name: String,
    pub(crate) input: Value,
}

/// pi's `shortenHomePath` for the tree rows: the user's home becomes `~`, everything else is
/// left alone.
fn tree_shorten_path(path: &str) -> String {
    let home = crate::home_dir();
    crate::shorten_display_path(path, None, home.as_deref())
}

fn tree_arg<'a>(input: &'a Value, key: &str) -> &'a str {
    input.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// pi's tree row for a tool call: `[read: ~/path:12-19]`, `[bash: cmd]`, and so on.
fn tree_tool_call_text(call: &TreeToolCall) -> String {
    let input = &call.input;
    let path_arg = |key: &str| {
        let path = tree_arg(input, key);
        if path.is_empty() {
            ".".to_owned()
        } else {
            tree_shorten_path(path)
        }
    };
    match call.name.as_str() {
        "read" => {
            let path = if tree_arg(input, "path").is_empty() {
                tree_arg(input, "file_path")
            } else {
                tree_arg(input, "path")
            };
            format!(
                "[read: {}{}]",
                tree_shorten_path(path),
                crate::read_line_range_suffix(input)
            )
        }
        "write" => format!("[write: {}]", tree_shorten_path(tree_arg(input, "path"))),
        "edit" => format!("[edit: {}]", tree_shorten_path(tree_arg(input, "path"))),
        "bash" => {
            let command = tree_arg(input, "command").replace(['\n', '\t'], " ");
            let command = command.trim();
            let truncated = command.chars().take(50).collect::<String>();
            format!(
                "[bash: {truncated}{}]",
                if command.chars().count() > 50 {
                    "..."
                } else {
                    ""
                }
            )
        }
        "grep" => format!(
            "[grep: /{}/ in {}]",
            tree_arg(input, "pattern"),
            path_arg("path")
        ),
        "find" => format!(
            "[find: {} in {}]",
            tree_arg(input, "pattern"),
            path_arg("path")
        ),
        "ls" => format!("[ls: {}]", path_arg("path")),
        name => {
            let args = sanitize_single_line(&input.to_string());
            let truncated = args.chars().take(40).collect::<String>();
            format!(
                "[{name}: {truncated}{}]",
                if args.chars().count() > 40 { "..." } else { "" }
            )
        }
    }
}

fn tree_tool_call_text_for(tool_calls: &HashMap<String, TreeToolCall>, id: &str) -> Option<String> {
    tool_calls.get(id).map(tree_tool_call_text)
}

/// The text pi prints for one tree row, and its own label when the entry carries one.
pub(crate) fn session_tree_entry_text(
    kind: &str,
    data: &Value,
    tool_calls: &HashMap<String, TreeToolCall>,
) -> (String, Option<String>) {
    let label = data
        .get("label")
        .and_then(Value::as_str)
        .filter(|label| !label.is_empty())
        .map(sanitize_single_line);
    let text = if kind == "message" {
        let role = data
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("message");
        let payload = data.get("payload").unwrap_or(&Value::Null);
        let mut preview = session_tree_payload_text(payload);
        match role {
            "user" | "user_at" | "user_with_images" => {
                if preview.is_empty()
                    && payload
                        .get("images")
                        .and_then(Value::as_array)
                        .is_some_and(|images| !images.is_empty())
                {
                    preview = "(image message)".to_owned();
                }
                format!("user: {}", sanitize_single_line(&preview))
            }
            "assistant" => {
                if preview.trim().is_empty() {
                    let stop_reason = payload
                        .get("stop_reason")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if stop_reason == "aborted" {
                        "assistant: (aborted)".to_owned()
                    } else if stop_reason == "error" {
                        "assistant: (error)".to_owned()
                    } else {
                        "assistant: (no content)".to_owned()
                    }
                } else {
                    format!("assistant: {}", sanitize_single_line(&preview))
                }
            }
            "tool_result" => payload
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| tree_tool_call_text_for(tool_calls, id))
                .unwrap_or_else(|| "[tool]".to_owned()),
            other => format!("{other}: {}", sanitize_single_line(&preview)),
        }
    } else {
        match kind {
            "custom_message" if data["customType"] == vanora_core::RUNTIME_NOTIFICATION_TYPE => {
                let text = data["content"].as_str().unwrap_or_default();
                format!("[runtime]: {}", sanitize_single_line(text))
            }
            "model_change" => {
                let model = data
                    .get("model_id")
                    .or_else(|| data.get("modelId"))
                    .or_else(|| data.get("model"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                format!("[model: {}]", sanitize_single_line(model))
            }
            "thinking_level_change" => {
                let level = data
                    .get("thinking_level")
                    .or_else(|| data.get("thinkingLevel"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                format!("[thinking: {}]", sanitize_single_line(level))
            }
            "agent_settings_change" => "[settings]".to_owned(),
            "context_edit" => "[context edit]".to_owned(),
            COMPACTION_ENTRY_KIND => {
                let summary = data
                    .get("summary")
                    .and_then(Value::as_str)
                    .map(sanitize_single_line)
                    .unwrap_or_default();
                let tokens_before = data
                    .get("tokensBefore")
                    .and_then(Value::as_u64)
                    .unwrap_or_default();
                if summary.trim().is_empty() {
                    if tokens_before > 0 {
                        format!("[compaction: ~{tokens_before} tokens before]")
                    } else {
                        "[compaction]".to_owned()
                    }
                } else {
                    format!("compaction: {summary}")
                }
            }
            "goal_state" => "[goal]".to_owned(),
            "todo_state" => "[todos]".to_owned(),
            "codemode_store" => "[codemode]".to_owned(),
            "workspace_checkpoint" => "[workspace checkpoint]".to_owned(),
            other => format!("[{other}]"),
        }
    };
    let text = text.chars().take(120).collect::<String>();
    (text, label)
}

/// Whether an entry's content carries any non-empty text, which is what pi checks before it
/// hides a tool-call-only assistant row.
fn session_tree_content_has_text(content: &Value) -> bool {
    match content {
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(blocks) => blocks.iter().any(|block| {
            block.get("type").and_then(Value::as_str) == Some("text")
                && block
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.trim().is_empty())
        }),
        Value::Object(_) => {
            content
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty())
                || content
                    .get("content")
                    .is_some_and(session_tree_content_has_text)
        }
        _ => false,
    }
}

/// Whether one raw entry is an assistant message that carries tool calls but no text. The
/// default tree hides these rows unless the entry is the current leaf.
fn session_tree_entry_is_tool_call_only(entry: &Value) -> bool {
    if entry.get("kind").and_then(Value::as_str) == Some("message") {
        let data = entry.get("data").unwrap_or(&Value::Null);
        if data.get("type").and_then(Value::as_str) != Some("assistant") {
            return false;
        }
        let payload = data.get("payload").unwrap_or(&Value::Null);
        let has_text = !session_tree_payload_text(payload).trim().is_empty();
        let stop = payload
            .get("stop_reason")
            .and_then(Value::as_str)
            .unwrap_or_default();
        return !has_text && !matches!(stop, "error" | "aborted");
    }
    if entry.get("type").and_then(Value::as_str) != Some("message") {
        return false;
    }
    let message = entry.get("message").unwrap_or(&Value::Null);
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return false;
    }
    let has_text = session_tree_content_has_text(message.get("content").unwrap_or(&Value::Null));
    let stop = message
        .get("stopReason")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let error_or_aborted = !stop.is_empty() && stop != "stop" && stop != "toolUse";
    !has_text && !error_or_aborted
}
pub(crate) fn session_tree_text_is_bookkeeping(text: &str) -> bool {
    [
        "[model:",
        "[thinking:",
        "[settings]",
        "[context edit]",
        "[goal]",
        "[todos]",
        "[codemode]",
        "[workspace checkpoint]",
    ]
    .iter()
    .any(|prefix| text.starts_with(prefix))
}

/// Whether a formatted session tree row represents a tool result entry (`[read: ...]`,
/// `[bash: ...]`, `[tool]`, or legacy `"tool_result "` fixtures).
pub(crate) fn session_tree_text_is_tool(text: &str) -> bool {
    if text.starts_with("tool_result ") {
        return true;
    }
    if session_tree_text_is_bookkeeping(text)
        || text.starts_with("[runtime]: ")
        || text == "[compaction]"
        || text.starts_with("[compaction:")
        || text == "[branch_summary]"
        || text.starts_with("[branch_summary:")
        || text == "[custom]"
        || text == "[custom_message]"
        || text == "[session_info]"
        || text == "[label]"
    {
        return false;
    }
    text.starts_with('[') && (text.contains(": ") || text.ends_with(']'))
}

/// The entry text in the runs pi colours: the role prefix takes the colour of the role and the
/// rest stays in the default foreground, while a tool entry is muted and a bookkeeping entry is
/// dimmed as a whole.
fn session_tree_text_runs(node: &SessionTreeNode) -> Vec<TreeTextRun> {
    let text = node.text.as_str();
    let run = |foreground: Option<&'static str>, text: &str| TreeTextRun {
        text: text.to_owned(),
        foreground,
    };
    if let Some(rest) = text.strip_prefix("user: ") {
        return vec![run(Some("accent"), "user: "), run(None, rest)];
    }
    if let Some(rest) = text.strip_prefix("assistant: ") {
        let rest_color = matches!(rest, "(aborted)" | "(no text)").then_some("muted");
        return vec![run(Some("success"), "assistant: "), run(rest_color, rest)];
    }
    if let Some(rest) = text.strip_prefix("[runtime]: ") {
        return vec![
            run(Some("customMessageLabel"), "[runtime]: "),
            run(None, rest),
        ];
    }
    if session_tree_text_is_tool(text) {
        return vec![run(Some("muted"), text)];
    }
    if session_tree_text_is_bookkeeping(text) {
        return vec![run(Some("dim"), text)];
    }
    vec![run(None, text)]
}

fn session_tree_node_matches_filter(node: &SessionTreeNode, filter: SessionTreeFilter) -> bool {
    match filter {
        SessionTreeFilter::Default => !session_tree_text_is_bookkeeping(&node.text),
        SessionTreeFilter::NoTools => {
            !session_tree_text_is_bookkeeping(&node.text) && !session_tree_text_is_tool(&node.text)
        }
        SessionTreeFilter::UserOnly => node.text.starts_with("user: "),
        SessionTreeFilter::LabeledOnly => node.label.is_some(),
        SessionTreeFilter::All => true,
    }
}

fn session_tree_node_matches_search(node: &SessionTreeNode, query: &str) -> bool {
    let searchable = format!(
        "{} {}",
        node.text,
        node.label.as_deref().unwrap_or_default()
    )
    .to_lowercase();
    query
        .split_whitespace()
        .all(|token| searchable.contains(&token.to_lowercase()))
}

fn session_tree_node_is_visible(
    tree: &SessionTreeState,
    id: EntryId,
    node: &SessionTreeNode,
) -> bool {
    if node.tool_call_only && tree.leaf != Some(id) {
        return false;
    }
    session_tree_node_matches_filter(node, tree.filter)
        && session_tree_node_matches_search(node, &tree.search_query)
}

/// Pi renders a label timestamp as a short clock, adding the date when the
/// label was not created today. Vanora timestamps are UTC ISO-8601.
fn format_label_timestamp(timestamp: &str) -> Option<String> {
    let date = timestamp.get(0..10)?;
    let time = timestamp.get(11..16)?;
    if !time
        .as_bytes()
        .get(2)
        .is_some_and(|separator| *separator == b':')
    {
        return None;
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()?;
    let now = vanora_core::pi_iso_timestamp(now_ms)?;
    let now_date = now.get(0..10)?;
    if date == now_date {
        return Some(time.to_owned());
    }
    let year = date.get(0..4)?;
    let month = date.get(5..7)?.parse::<u32>().ok()?;
    let day = date.get(8..10)?.parse::<u32>().ok()?;
    if year == now.get(0..4)? {
        return Some(format!("{month}/{day} {time}"));
    }
    Some(format!("{}/{}/{} {time}", year.get(2..4)?, month, day))
}

fn session_tree_sort_active_first(ids: &mut [EntryId], active_path: &HashSet<EntryId>) {
    if let Some(position) = ids.iter().position(|id| active_path.contains(id)) {
        ids[..=position].rotate_right(1);
    }
}

/// A row of the visible tree, with the indentation and gutter state pi's flatten pass computes.
#[derive(Clone, Debug)]
struct TreeLayoutRow {
    id: EntryId,
    indent: usize,
    show_connector: bool,
    is_last: bool,
    gutters: Vec<(usize, bool)>,
    is_virtual_root_child: bool,
}

/// Whether a node can fold: it has visible children and is either a visible root or the first
/// child of a visible branch.
fn session_tree_is_foldable(
    id: EntryId,
    visible_parent: &HashMap<EntryId, Option<EntryId>>,
    visible_children: &HashMap<Option<EntryId>, Vec<EntryId>>,
) -> bool {
    let Some(children) = visible_children.get(&Some(id)) else {
        return false;
    };
    if children.is_empty() {
        return false;
    }
    match visible_parent.get(&id).copied().flatten() {
        None => true,
        Some(parent) => visible_children
            .get(&Some(parent))
            .is_some_and(|siblings| siblings.len() > 1),
    }
}

/// The indentation pi paints: gutters at ancestor branch points, the connector at the entry's own
/// level, and the fold glyph on that connector.
fn session_tree_prefix(
    indent: usize,
    gutters: &[(usize, bool)],
    show_connector: bool,
    is_last: bool,
    folded: bool,
    foldable: bool,
) -> String {
    let connector_position = indent.checked_sub(1);
    let mut prefix = String::with_capacity(indent * 3);
    for level in 0..indent {
        if let Some((_, show)) = gutters.iter().find(|(position, _)| *position == level) {
            prefix.push(if *show { '│' } else { ' ' });
            prefix.push_str("  ");
        } else if show_connector && Some(level) == connector_position {
            prefix.push(if is_last { '└' } else { '├' });
            prefix.push(if folded {
                '⊞'
            } else if foldable {
                '⊟'
            } else {
                '─'
            });
            prefix.push(' ');
        } else {
            prefix.push_str("   ");
        }
    }
    prefix
}

/// The visible entry IDs in full-tree pre-order, with hidden entries replaced by their children
/// and folded entries cutting off their subtree.
fn session_tree_visible_ids(tree: &SessionTreeState) -> Vec<EntryId> {
    let mut ordered = Vec::new();
    let mut stack = tree.roots.iter().rev().copied().collect::<Vec<_>>();
    while let Some(id) = stack.pop() {
        let Some(node) = tree.nodes.get(&id) else {
            continue;
        };
        let folded = tree.folded.contains(&id);
        if session_tree_node_is_visible(tree, id, node) {
            ordered.push(id);
        }
        if !folded {
            stack.extend(node.children.iter().rev().copied());
        }
    }
    ordered
}

/// The nearest visible ancestor of `id`, or `None` when the entry is a visible root.
fn session_tree_visible_parent(
    tree: &SessionTreeState,
    visible: &HashSet<EntryId>,
    id: EntryId,
) -> Option<EntryId> {
    let mut parent = tree.nodes.get(&id).and_then(|node| node.parent_id);
    while let Some(current) = parent {
        if visible.contains(&current) {
            return Some(current);
        }
        parent = tree.nodes.get(&current).and_then(|node| node.parent_id);
    }
    None
}

/// The index of the entry, or of its nearest visible ancestor, in `items`.
pub(crate) fn tree_nearest_visible_index(
    tree: &SessionTreeState,
    items: &[BranchPickerItem],
    entry_id: Option<EntryId>,
) -> Option<usize> {
    let mut current = entry_id;
    while let Some(id) = current {
        if let Some(index) = items.iter().position(|item| item.entry_id == Some(id)) {
            return Some(index);
        }
        current = tree.nodes.get(&id).and_then(|node| node.parent_id);
    }
    None
}

/// Flatten the visible tree into rows, using pi's indentation rules: a single-child chain stays
/// flat, a branch point indents its children by one level, and gutters carry the branch lines
/// down to their descendants.
pub(crate) fn flatten_session_tree(tree: &SessionTreeState) -> Vec<BranchPickerItem> {
    let visible_ids = session_tree_visible_ids(tree);
    let visible = visible_ids.iter().copied().collect::<HashSet<_>>();
    let mut visible_parent = HashMap::with_capacity(visible_ids.len());
    let mut visible_children: HashMap<Option<EntryId>, Vec<EntryId>> = HashMap::new();
    for id in &visible_ids {
        let parent = session_tree_visible_parent(tree, &visible, *id);
        visible_parent.insert(*id, parent);
        visible_children.entry(parent).or_default().push(*id);
    }
    let roots = visible_children.get(&None).cloned().unwrap_or_default();
    let multiple_roots = roots.len() > 1;
    let mut rows: Vec<TreeLayoutRow> = Vec::with_capacity(visible_ids.len());
    struct Frame {
        id: EntryId,
        indent: usize,
        just_branched: bool,
        show_connector: bool,
        is_last: bool,
        gutters: Vec<(usize, bool)>,
        is_virtual_root_child: bool,
    }
    let mut stack = Vec::new();
    for (index, id) in roots.iter().enumerate().rev() {
        stack.push(Frame {
            id: *id,
            indent: usize::from(multiple_roots),
            just_branched: multiple_roots,
            show_connector: multiple_roots,
            is_last: index + 1 == roots.len(),
            gutters: Vec::new(),
            is_virtual_root_child: multiple_roots,
        });
    }
    while let Some(frame) = stack.pop() {
        let display_indent = if multiple_roots {
            frame.indent.saturating_sub(1)
        } else {
            frame.indent
        };
        rows.push(TreeLayoutRow {
            id: frame.id,
            indent: display_indent,
            show_connector: frame.show_connector,
            is_last: frame.is_last,
            gutters: frame.gutters.clone(),
            is_virtual_root_child: frame.is_virtual_root_child,
        });
        let children = visible_children
            .get(&Some(frame.id))
            .cloned()
            .unwrap_or_default();
        let multiple_children = children.len() > 1;
        let child_indent = if multiple_children || (frame.just_branched && frame.indent > 0) {
            frame.indent + 1
        } else {
            frame.indent
        };
        let connector_displayed = frame.show_connector && !frame.is_virtual_root_child;
        let connector_position = display_indent.saturating_sub(1);
        let mut child_gutters = frame.gutters;
        if connector_displayed {
            child_gutters.push((connector_position, !frame.is_last));
        }
        for (index, child) in children.iter().enumerate().rev() {
            stack.push(Frame {
                id: *child,
                indent: child_indent,
                just_branched: multiple_children,
                show_connector: multiple_children,
                is_last: index + 1 == children.len(),
                gutters: child_gutters.clone(),
                is_virtual_root_child: false,
            });
        }
    }
    rows.into_iter()
        .filter_map(|row| {
            let node = tree.nodes.get(&row.id)?;
            let folded = tree.folded.contains(&row.id);
            let foldable = session_tree_is_foldable(row.id, &visible_parent, &visible_children);
            let connector_displayed = row.show_connector && !row.is_virtual_root_child;
            let fold_marker = if folded && !connector_displayed {
                "⊞ "
            } else {
                ""
            };
            let label_timestamp = if tree.show_label_timestamps {
                node.label_timestamp
                    .as_deref()
                    .and_then(format_label_timestamp)
            } else {
                None
            };
            Some(BranchPickerItem {
                entry_id: Some(row.id),
                row: BranchPickerRow::Tree(TreeRow {
                    prefix: session_tree_prefix(
                        row.indent,
                        &row.gutters,
                        connector_displayed,
                        row.is_last,
                        folded,
                        foldable,
                    ),
                    fold_marker,
                    foldable,
                    on_active_path: tree.active_path.contains(&row.id),
                    label: node.label.clone(),
                    label_timestamp,
                    content: session_tree_text_runs(node),
                }),
            })
        })
        .collect()
}

fn session_tree_content_text(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.to_owned();
    }
    if let Some(blocks) = value.as_array() {
        let mut parts = Vec::new();
        let mut had_image = false;
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                        parts.push(text.to_owned());
                    }
                }
                Some("image") => had_image = true,
                _ => {}
            }
        }
        if parts.is_empty() && had_image {
            return "(image message)".to_owned();
        }
        return parts.join("\n");
    }
    session_tree_payload_text(value)
}

fn session_tree_remote_entry_text(
    entry: &Value,
    tool_calls: &HashMap<String, TreeToolCall>,
) -> String {
    if let (Some(kind), Some(data)) = (entry.get("kind").and_then(Value::as_str), entry.get("data"))
    {
        let (text, _) = session_tree_entry_text(kind, data, tool_calls);
        return text;
    }
    let kind = entry.get("type").and_then(Value::as_str).unwrap_or("entry");
    if kind == "message" {
        let message = entry.get("message").unwrap_or(&Value::Null);
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("message");
        let preview = session_tree_content_text(message.get("content").unwrap_or(&Value::Null));
        return match role {
            "user" => {
                if preview.is_empty() {
                    "user: (image message)".to_owned()
                } else {
                    format!("user: {}", sanitize_single_line(&preview))
                }
            }
            "assistant" => {
                if preview.trim().is_empty() {
                    let stop = message
                        .get("stopReason")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if stop == "aborted" {
                        "assistant: (aborted)".to_owned()
                    } else if let Some(error) = message.get("errorMessage").and_then(Value::as_str)
                    {
                        format!(
                            "assistant: {}",
                            sanitize_single_line(error)
                                .chars()
                                .take(80)
                                .collect::<String>()
                        )
                    } else if stop == "error" {
                        "assistant: (error)".to_owned()
                    } else {
                        "assistant: (no content)".to_owned()
                    }
                } else {
                    format!("assistant: {}", sanitize_single_line(&preview))
                }
            }
            "toolResult" | "tool_result" => message
                .get("toolCallId")
                .and_then(Value::as_str)
                .and_then(|id| tree_tool_call_text_for(tool_calls, id))
                .unwrap_or_else(|| {
                    format!(
                        "[{}]",
                        message
                            .get("toolName")
                            .and_then(Value::as_str)
                            .unwrap_or("tool")
                    )
                }),
            other => format!("{other}: {}", sanitize_single_line(&preview)),
        };
    }
    let (text, _) = session_tree_entry_text(kind, entry, tool_calls);
    text
}
fn session_tree_remote_parent_id(entry: &Value) -> Option<EntryId> {
    entry
        .get("parent_id")
        .or_else(|| entry.get("parentId"))
        .and_then(Value::as_str)
        .and_then(|id| id.parse().ok())
}

/// Walk a nested tree in pre-order with an explicit stack: a session nests as
/// deep as it is long, too deep to recurse over.
fn collect_remote_tree_tool_calls(nodes: &[Value], tool_calls: &mut HashMap<String, TreeToolCall>) {
    let mut stack = nodes.iter().rev().collect::<Vec<_>>();
    while let Some(node) = stack.pop() {
        collect_entry_tool_calls(node.get("entry").unwrap_or(node), tool_calls);
        if let Some(children) = node.get("children").and_then(Value::as_array) {
            stack.extend(children.iter().rev());
        }
    }
}

/// Record the name and arguments of each tool call in one entry, raw or Pi-shaped.
fn collect_entry_tool_calls(entry: &Value, tool_calls: &mut HashMap<String, TreeToolCall>) {
    if entry.get("kind").and_then(Value::as_str) == Some("message")
        && entry.pointer("/data/type").and_then(Value::as_str) == Some("assistant")
        && let Some(calls) = entry
            .pointer("/data/payload/tool_calls")
            .and_then(Value::as_array)
    {
        for call in calls {
            if let (Some(id), Some(name)) = (
                call.get("id").and_then(Value::as_str),
                call.get("name").and_then(Value::as_str),
            ) {
                tool_calls.insert(
                    id.to_owned(),
                    TreeToolCall {
                        name: name.to_owned(),
                        input: call.get("input").cloned().unwrap_or(Value::Null),
                    },
                );
            }
        }
    }
    if let Some(blocks) = entry.pointer("/message/content").and_then(Value::as_array) {
        for block in blocks {
            if block.get("type").and_then(Value::as_str) == Some("toolCall")
                && let (Some(id), Some(name)) = (
                    block.get("id").and_then(Value::as_str),
                    block.get("name").and_then(Value::as_str),
                )
            {
                tool_calls.insert(
                    id.to_owned(),
                    TreeToolCall {
                        name: name.to_owned(),
                        input: block.get("arguments").cloned().unwrap_or(Value::Null),
                    },
                );
            }
        }
    }
}
/// One tree node without its children. `label` and `label_timestamp` are the
/// node's own, falling back to the entry's fields.
fn session_tree_node(
    entry: &Value,
    label: Option<&str>,
    label_timestamp: Option<String>,
    parent_id: Option<EntryId>,
    tool_calls: &HashMap<String, TreeToolCall>,
) -> SessionTreeNode {
    SessionTreeNode {
        parent_id,
        children: Vec::new(),
        text: session_tree_remote_entry_text(entry, tool_calls),
        tool_call_only: session_tree_entry_is_tool_call_only(entry),
        label: label
            .or_else(|| entry.get("label").and_then(Value::as_str))
            .filter(|label| !label.is_empty())
            .map(sanitize_single_line),
        label_timestamp: label_timestamp.or_else(|| {
            entry
                .get("labelTimestamp")
                .and_then(Value::as_str)
                .map(str::to_owned)
        }),
    }
}

/// Insert the nodes of a nested tree in pre-order and return its roots. A
/// node whose ID does not parse is skipped together with its subtree.
fn insert_remote_session_tree_nodes(
    tree: &[Value],
    tool_calls: &HashMap<String, TreeToolCall>,
    nodes: &mut HashMap<EntryId, SessionTreeNode>,
) -> Vec<EntryId> {
    let mut roots = Vec::new();
    let mut stack = tree
        .iter()
        .rev()
        .map(|node| (node, None))
        .collect::<Vec<(&Value, Option<EntryId>)>>();
    while let Some((node, inherited_parent)) = stack.pop() {
        let entry = node.get("entry").unwrap_or(node);
        let Some(id) = entry
            .get("id")
            .and_then(Value::as_str)
            .and_then(|id| id.parse::<EntryId>().ok())
        else {
            continue;
        };
        let label = node
            .get("label")
            .or_else(|| entry.get("label"))
            .and_then(Value::as_str);
        let label_timestamp = node
            .get("labelTimestamp")
            .or_else(|| entry.get("labelTimestamp"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let parent_id = session_tree_remote_parent_id(entry).or(inherited_parent);
        nodes.insert(
            id,
            session_tree_node(entry, label, label_timestamp, parent_id, tool_calls),
        );
        match inherited_parent {
            Some(parent) => {
                if let Some(parent) = nodes.get_mut(&parent) {
                    parent.children.push(id);
                }
            }
            None => roots.push(id),
        }
        if let Some(children) = node.get("children").and_then(Value::as_array) {
            stack.extend(children.iter().rev().map(|child| (child, Some(id))));
        }
    }
    roots
}

/// Build the tree view from a nested tree, such as a server's `get_tree`.
pub(crate) fn session_tree_state_from_values(
    tree: &[Value],
    leaf_id: Option<&str>,
) -> Result<SessionTreeState, String> {
    let mut tool_calls = HashMap::new();
    collect_remote_tree_tool_calls(tree, &mut tool_calls);
    let mut nodes = HashMap::new();
    let roots = insert_remote_session_tree_nodes(tree, &tool_calls, &mut nodes);
    if nodes.is_empty() {
        return Err("server returned an empty session tree".to_owned());
    }
    Ok(finish_session_tree_state(nodes, roots, leaf_id))
}

/// Build the tree view of a local session from its flat entries, in append
/// order, without the nested projection: a linear session nests as deep as it
/// is long. The result matches [`session_tree_state_from_values`] over
/// `nested_tree(SessionTreeOrder::Append, ..)` of the same snapshot.
pub(crate) fn session_tree_state_from_entries(
    entries: &[Value],
    labels: &HashMap<String, vanora_core::SessionEntryLabel>,
    leaf_id: Option<&str>,
) -> Result<SessionTreeState, String> {
    let mut tool_calls = HashMap::new();
    for entry in entries {
        collect_entry_tool_calls(entry, &mut tool_calls);
    }
    let mut index_by_id = HashMap::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        if let Some(id) = entry.get("id").and_then(Value::as_str) {
            index_by_id.insert(id, index);
        }
    }
    // Place each entry like the nested projection does: under an earlier
    // entry named by `parent_id`, else as a root. Entries whose ID does not
    // parse are left out with everything below them.
    let mut placed_ids = Vec::<Option<EntryId>>::with_capacity(entries.len());
    let mut nodes = HashMap::with_capacity(entries.len());
    let mut roots = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let raw_id = entry.get("id").and_then(Value::as_str);
        let structural_parent = entry
            .get("parent_id")
            .and_then(Value::as_str)
            .filter(|parent| Some(*parent) != raw_id)
            .and_then(|parent| index_by_id.get(parent).copied())
            .filter(|parent| *parent < index);
        let placed = match (
            raw_id.and_then(|id| id.parse::<EntryId>().ok()),
            structural_parent,
        ) {
            (Some(id), Some(parent)) => placed_ids[parent].map(|parent| (id, Some(parent))),
            (Some(id), None) => Some((id, None)),
            (None, _) => None,
        };
        placed_ids.push(placed.map(|(id, _)| id));
        let Some((id, structural_parent)) = placed else {
            continue;
        };
        let label = raw_id.and_then(|id| labels.get(id));
        let label_timestamp =
            label.and_then(|label| vanora_core::pi_iso_timestamp(label.timestamp_ms));
        let parent_id = session_tree_remote_parent_id(entry).or(structural_parent);
        nodes.insert(
            id,
            session_tree_node(
                entry,
                label.map(|label| label.label.as_str()),
                label_timestamp,
                parent_id,
                &tool_calls,
            ),
        );
        match structural_parent {
            Some(parent) => {
                if let Some(parent) = nodes.get_mut(&parent) {
                    parent.children.push(id);
                }
            }
            None => roots.push(id),
        }
    }
    if nodes.is_empty() {
        return Err("session has no readable entries".to_owned());
    }
    Ok(finish_session_tree_state(nodes, roots, leaf_id))
}

/// Mark the path to the leaf and order each branch with that path first.
fn finish_session_tree_state(
    mut nodes: HashMap<EntryId, SessionTreeNode>,
    mut roots: Vec<EntryId>,
    leaf_id: Option<&str>,
) -> SessionTreeState {
    let leaf = leaf_id
        .and_then(|id| id.parse::<EntryId>().ok())
        .filter(|id| nodes.contains_key(id));
    let mut active_path = HashSet::new();
    let mut cursor = leaf;
    while let Some(id) = cursor {
        if !active_path.insert(id) {
            break;
        }
        cursor = nodes.get(&id).and_then(|node| node.parent_id);
    }
    for node in nodes.values_mut() {
        session_tree_sort_active_first(&mut node.children, &active_path);
    }
    session_tree_sort_active_first(&mut roots, &active_path);
    SessionTreeState {
        nodes,
        roots,
        active_path,
        folded: HashSet::new(),
        leaf,
        filter: SessionTreeFilter::Default,
        search_query: LineEditor::default(),
        show_label_timestamps: false,
    }
}

pub(crate) fn refresh_branch_picker_tree(picker: &mut BranchPicker) {
    let previous = picker
        .items
        .get(picker.selected)
        .and_then(|item| item.entry_id)
        .or(picker.last_selected);
    let tree = picker.tree.clone();
    if let Some(tree) = tree.as_ref() {
        picker.items = flatten_session_tree(tree);
    }
    let selected = tree
        .as_ref()
        .and_then(|tree| tree_nearest_visible_index(tree, &picker.items, previous))
        .or_else(|| (!picker.items.is_empty()).then(|| picker.items.len() - 1));
    if let Some(selected) = selected {
        picker.selected = selected;
        picker.last_selected = picker.items[selected].entry_id;
    } else {
        picker.selected = 0;
    }
}

/// The nearest visible parent of `id` in the picker's rows.
fn tree_visible_parent(
    tree: &SessionTreeState,
    items: &[BranchPickerItem],
    id: EntryId,
) -> Option<EntryId> {
    let mut parent = tree.nodes.get(&id).and_then(|node| node.parent_id);
    while let Some(current) = parent {
        if items.iter().any(|item| item.entry_id == Some(current)) {
            return Some(current);
        }
        parent = tree.nodes.get(&current).and_then(|node| node.parent_id);
    }
    None
}

/// The visible children of `id`, in row order.
fn tree_visible_children(
    tree: &SessionTreeState,
    items: &[BranchPickerItem],
    id: EntryId,
) -> Vec<EntryId> {
    items
        .iter()
        .filter_map(|item| {
            let child = item.entry_id?;
            (tree_visible_parent(tree, items, child) == Some(id)).then_some(child)
        })
        .collect()
}

/// Pi's branch segment start: the first child of the nearest branch point walking up, or the
/// deepest single-child descendant walking down.
fn tree_branch_segment_start(
    tree: &SessionTreeState,
    items: &[BranchPickerItem],
    selected: usize,
    down: bool,
) -> Option<usize> {
    let selected_id = items.get(selected)?.entry_id?;
    let index_of = |id: EntryId| items.iter().position(|item| item.entry_id == Some(id));
    if down {
        let mut current = selected_id;
        loop {
            let children = tree_visible_children(tree, items, current);
            match children.len() {
                0 => return index_of(current),
                1 => current = children[0],
                _ => return index_of(children[0]),
            }
        }
    }
    let mut current = selected_id;
    loop {
        let Some(parent) = tree_visible_parent(tree, items, current) else {
            return index_of(current);
        };
        if tree_visible_children(tree, items, parent).len() > 1 {
            let segment_start = index_of(current)?;
            if segment_start < selected {
                return Some(segment_start);
            }
        }
        current = parent;
    }
}

pub(crate) fn session_tree_fold_or_up(picker: &mut BranchPicker) {
    let Some(item) = picker.items.get(picker.selected) else {
        return;
    };
    let Some(id) = item.entry_id else {
        return;
    };
    let foldable = matches!(&item.row, BranchPickerRow::Tree(row) if row.foldable);
    let Some(tree) = picker.tree.as_mut() else {
        return;
    };
    if foldable && !tree.folded.contains(&id) {
        tree.folded.insert(id);
        refresh_branch_picker_tree(picker);
        return;
    }
    if let Some(index) = tree_branch_segment_start(tree, &picker.items, picker.selected, false) {
        picker.selected = index;
    }
}

pub(crate) fn session_tree_unfold_or_down(picker: &mut BranchPicker) {
    let Some(item) = picker.items.get(picker.selected) else {
        return;
    };
    let Some(id) = item.entry_id else {
        return;
    };
    let Some(tree) = picker.tree.as_mut() else {
        return;
    };
    if tree.folded.remove(&id) {
        refresh_branch_picker_tree(picker);
        return;
    }
    if let Some(index) = tree_branch_segment_start(tree, &picker.items, picker.selected, true) {
        picker.selected = index;
    }
}

pub(crate) fn request_branch_tree(
    app: &mut App,
    tab_id: usize,
    reader: Option<SessionReadHandle>,
    session_id: Option<SessionId>,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    let (Some(reader), Some(session_id)) = (reader, session_id) else {
        app.status = "Session tree is available for local tabs".to_owned();
        return;
    };
    // The reader parses the whole session file, so the load runs off the event loop and
    // the picker is built from the snapshot the reply carries.
    app.status = "Loading session tree…".to_owned();
    let event_tx = event_tx.clone();
    tokio::spawn(async move {
        let loaded = tokio::task::spawn_blocking(move || reader.load_flat()).await;
        let snapshot = match loaded {
            Ok(Ok(snapshot)) => Ok(snapshot),
            Ok(Err(error)) => Err(format!("Could not load session: {error:#}")),
            Err(error) => Err(format!("session reader task failed: {error}")),
        };
        let _ = event_tx.send((
            tab_id,
            UiEvent::LocalTreeLoaded {
                session_id,
                snapshot,
            },
        ));
    });
}

pub(crate) fn install_branch_tree(
    app: &mut App,
    session_id: SessionId,
    snapshot: std::result::Result<vanora_core::SessionReadSnapshot, String>,
) {
    let snapshot = match snapshot {
        Ok(snapshot) => snapshot,
        Err(error) => {
            app.status = error;
            return;
        }
    };
    if snapshot.entries.is_empty() {
        app.status = "No session entries to show".to_owned();
        return;
    }
    let mut tree = match session_tree_state_from_entries(
        &snapshot.entries,
        &snapshot.labels,
        snapshot.active_leaf.as_deref(),
    ) {
        Ok(tree) => tree,
        Err(error) => {
            app.status = format!("Could not read session tree: {error}");
            return;
        }
    };
    tree.filter = app.tree_filter_mode;
    let items = flatten_session_tree(&tree);
    if items.is_empty() {
        app.status = "No session entries to show".to_owned();
        return;
    }
    let selected = tree_nearest_visible_index(&tree, &items, tree.leaf)
        .unwrap_or(items.len().saturating_sub(1));
    let last_selected = items.get(selected).and_then(|item| item.entry_id);
    app.branch_picker = Some(BranchPicker {
        session_id,
        kind: BranchPickerKind::Tree,
        items,
        selected,
        last_selected,
        tree: Some(tree),
    });
    app.status = "Session tree".to_owned();
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_tui_tree_command(
    app: &mut App,
    tab_id: usize,
    reader: Option<&SessionReadHandle>,
    session_id: Option<SessionId>,
    remote: bool,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    prompt: &str,
) -> bool {
    let trimmed = prompt.trim();
    let Some(argument) = trimmed.strip_prefix("/tree") else {
        return false;
    };
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return false;
    }
    if remote {
        if setting_tx.send(SessionSettingRequest::LoadTree).is_ok() {
            app.status = "Loading remote session tree…".to_owned();
        } else {
            app.status = "Remote session unavailable · tree was not requested".to_owned();
        }
    } else {
        request_branch_tree(app, tab_id, reader.cloned(), session_id, event_tx);
    }
    clear_submitted_command(app, prompt);
    true
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ClipboardCopySource {
    AssistantMessage,
    PromptInput,
    TranscriptSelection,
    LanPairingCode,
    SessionShare,
    BugReport,
    Editor(&'static str),
    Feedback,
    /// Text the `/im` setup panel offers to copy, named by the label.
    ImSetup(&'static str),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ClipboardMode {
    SystemWithTerminalFallback,
    System,
    Terminal,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum ClipboardCopyAttempt {
    SystemWritten,
    SendToTerminal { system_error: Option<String> },
    Failed(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ClipboardCopyDelivery {
    System,
    Terminal,
    Failed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ClipboardPasteTarget {
    Prompt,
    GoalEditor(u64),
    Question {
        interaction: InteractionKey,
        index: usize,
    },
    Editor(BracketedPasteTarget),
    SessionRename(SessionId),
    Login(u64),
    ImSetup(usize),
}

#[derive(Clone, Debug)]
pub(crate) enum ClipboardPayload {
    Text(String),
    Image(Vec<u8>),
    Empty,
    Error(String),
}

/// The most bytes one clipboard copy hands to a backend. A terminal drops an
/// OSC 52 sequence past roughly 100 KB, and the local helpers are no faster with
/// more text, so every copy source clips here before any write starts.
const MAX_CLIPBOARD_BYTES: usize = 100_000;

/// The longest base64 payload an OSC 52 sequence may carry, matching pi's
/// `MAX_OSC52_ENCODED_LENGTH`. The sequence wrapper itself is not counted.
const MAX_OSC52_ENCODED_BYTES: usize = 100_000;

/// The raw text bytes that encode to [`MAX_OSC52_ENCODED_BYTES`] of base64.
const MAX_OSC52_TEXT_BYTES: usize = MAX_OSC52_ENCODED_BYTES / 4 * 3;

/// The offset `MAX_CLIPBOARD_BYTES` falls back to so it never splits a UTF-8
/// character, or `None` when `text` already fits.
fn clipboard_byte_limit(text: &str) -> Option<usize> {
    if text.len() <= MAX_CLIPBOARD_BYTES {
        return None;
    }
    let mut end = MAX_CLIPBOARD_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    Some(end)
}

/// Truncates `text` in place to `MAX_CLIPBOARD_BYTES` on a character boundary
/// and reports whether it dropped bytes.
fn truncate_clipboard_text(text: &mut String) -> bool {
    match clipboard_byte_limit(text) {
        Some(end) => {
            text.truncate(end);
            true
        }
        None => false,
    }
}

/// One local executable that copies stdin into the system clipboard.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ClipboardTool {
    program: &'static str,
    args: &'static [&'static str],
}

/// The local helpers to try, in order, once arboard cannot reach the system
/// clipboard.
#[cfg(target_os = "linux")]
fn clipboard_fallback_tools() -> Vec<ClipboardTool> {
    let wayland = env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty())
        || env::var_os("XDG_SESSION_TYPE")
            .and_then(|value| value.to_str().map(str::to_owned))
            .is_some_and(|value| value.eq_ignore_ascii_case("wayland"));
    let x11 = env::var_os("DISPLAY").is_some_and(|value| !value.is_empty());
    let termux = env::var_os("TERMUX_VERSION").is_some_and(|value| !value.is_empty());
    linux_clipboard_tools(wayland, x11, termux)
}

/// The Linux chain. `wl-copy` only reaches a Wayland compositor, and the X11
/// helpers still work under XWayland, so they follow it instead of replacing it.
/// Headless sessions without any display or Termux marker return an empty chain
/// instead of spawning helpers that cannot reach a clipboard.
#[cfg(target_os = "linux")]
fn linux_clipboard_tools(wayland: bool, x11: bool, termux: bool) -> Vec<ClipboardTool> {
    let mut tools = Vec::new();
    if wayland {
        tools.push(ClipboardTool {
            program: "wl-copy",
            args: &[],
        });
    }
    if x11 || wayland {
        tools.push(ClipboardTool {
            program: "xclip",
            args: &["-selection", "clipboard"],
        });
        tools.push(ClipboardTool {
            program: "xsel",
            args: &["--clipboard", "--input"],
        });
    }
    if termux {
        tools.push(ClipboardTool {
            program: "termux-clipboard-set",
            args: &[],
        });
    }
    tools
}

#[cfg(target_os = "macos")]
fn clipboard_fallback_tools() -> Vec<ClipboardTool> {
    vec![ClipboardTool {
        program: "pbcopy",
        args: &[],
    }]
}

#[cfg(target_os = "windows")]
fn clipboard_fallback_tools() -> Vec<ClipboardTool> {
    vec![ClipboardTool {
        program: "clip",
        args: &[],
    }]
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn clipboard_fallback_tools() -> Vec<ClipboardTool> {
    Vec::new()
}

/// Runs each helper until one takes `text`. The error names every helper tried,
/// because a bare "system clipboard unavailable" cannot be debugged.
fn write_clipboard_with_tools(
    tools: &[ClipboardTool],
    text: &str,
    mut write: impl FnMut(&ClipboardTool, &str) -> std::result::Result<(), String>,
) -> std::result::Result<(), String> {
    if tools.is_empty() {
        return Err("no local clipboard helper is available on this platform".to_owned());
    }
    let mut failures = Vec::new();
    for tool in tools {
        match write(tool, text) {
            Ok(()) => return Ok(()),
            Err(error) => failures.push(format!("{} ({error})", tool.program)),
        }
    }
    Err(format!(
        "local clipboard helpers failed: {}",
        failures.join(", ")
    ))
}

/// Writes `text` to `tool`'s stdin without a shell, so the payload arrives byte
/// for byte and no helper argument is ever re-parsed.
fn run_clipboard_tool(tool: &ClipboardTool, text: &str) -> std::result::Result<(), String> {
    use std::process::{Command, Stdio};

    let mut child = Command::new(tool.program)
        .env_remove(vanora_core::OSC7577_TOKEN_ENV)
        .args(tool.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("could not start: {error}"))?;
    let written = match child.stdin.as_mut() {
        Some(stdin) => stdin.write_all(text.as_bytes()),
        None => Ok(()),
    };
    // Every helper copies until stdin closes, so the pipe is closed before waiting.
    let _ = child.stdin.take();
    let status = child
        .wait()
        .map_err(|error| format!("could not wait for the helper: {error}"))?;
    if !status.success() {
        return Err(format!("exited with {status}"));
    }
    written.map_err(|error| format!("could not write the payload: {error}"))
}

pub(crate) struct SystemClipboard {
    #[cfg(target_os = "linux")]
    native: Arc<Mutex<Option<arboard::Clipboard>>>,
}

impl SystemClipboard {
    pub(crate) fn acquire() -> Self {
        #[cfg(target_os = "linux")]
        let native = {
            // The TUI and its blocking copy tasks share ownership. The weak reference lets
            // the last holder drop the handle and hand the contents to a clipboard manager.
            static CURRENT: Mutex<std::sync::Weak<Mutex<Option<arboard::Clipboard>>>> =
                Mutex::new(std::sync::Weak::new());
            let mut current = CURRENT
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            current.upgrade().unwrap_or_else(|| {
                let native = Arc::new(Mutex::new(None));
                *current = Arc::downgrade(&native);
                native
            })
        };
        Self {
            #[cfg(target_os = "linux")]
            native,
        }
    }
}

fn open_and_write_clipboard(text: &str) -> std::result::Result<arboard::Clipboard, String> {
    let mut clipboard = arboard::Clipboard::new().map_err(|error| error.to_string())?;
    clipboard
        .set_text(text.to_owned())
        .map_err(|error| error.to_string())?;
    Ok(clipboard)
}

fn clipboard_mode(read_env: impl Fn(&str) -> Option<OsString>) -> ClipboardMode {
    clipboard_mode_for_platform(read_env, cfg!(target_os = "linux"))
}

fn clipboard_mode_for_platform(
    read_env: impl Fn(&str) -> Option<OsString>,
    is_linux: bool,
) -> ClipboardMode {
    match read_env("VANORA_CLIPBOARD")
        .as_deref()
        .and_then(std::ffi::OsStr::to_str)
    {
        Some("system") => ClipboardMode::System,
        Some("terminal") => ClipboardMode::Terminal,
        _ => {
            let osc52_override = read_env("PI_CLIPBOARD_OSC52")
                .as_deref()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"));
            if osc52_override || uses_terminal_clipboard(&read_env, is_linux) {
                ClipboardMode::Terminal
            } else {
                ClipboardMode::SystemWithTerminalFallback
            }
        }
    }
}

/// Detects remote shells, web/remote IDE terminals (`code-server`, VS Code
/// Remote, Codespaces, Devcontainers), WezTerm remote mux domains, and headless
/// Linux sessions where the host OS clipboard does not belong to the user's
/// client terminal.
fn uses_terminal_clipboard(read_env: impl Fn(&str) -> Option<OsString>, is_linux: bool) -> bool {
    let has_non_empty = |name: &str| read_env(name).is_some_and(|value| !value.is_empty());
    let remote_marker = [
        "SSH_CONNECTION",
        "SSH_CLIENT",
        "SSH_TTY",
        "MOSH_CONNECTION",
        "VSCODE_IPC_HOOK_CLI",
        "CODESPACES",
        "REMOTE_CONTAINERS",
    ]
    .into_iter()
    .any(has_non_empty);
    if remote_marker {
        return true;
    }
    if read_env("BROWSER").is_some_and(|value| {
        let value = value.to_string_lossy();
        value.contains("code-server") || value.contains("helpers/browser")
    }) {
        return true;
    }
    // Local GUI WezTerm binds `gui-sock-<pid>`, while `wezterm ssh` /
    // `wezterm-mux-server` exposes a non-GUI mux socket (`sock`).
    if read_env("WEZTERM_UNIX_SOCKET").is_some_and(|value| {
        !value.is_empty()
            && !std::path::Path::new(&value)
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|name| name.starts_with("gui-sock"))
    }) {
        return true;
    }
    if is_linux {
        let has_local_display = [
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "TERMUX_VERSION",
            "WSL_DISTRO_NAME",
            "WSL_INTEROP",
        ]
        .into_iter()
        .any(has_non_empty);
        if !has_local_display {
            return true;
        }
    }
    false
}

impl ClipboardMode {
    fn system_write_failed(self, error: String) -> ClipboardCopyAttempt {
        if self == Self::SystemWithTerminalFallback {
            ClipboardCopyAttempt::SendToTerminal {
                system_error: Some(error),
            }
        } else {
            ClipboardCopyAttempt::Failed(error)
        }
    }
}

fn try_system_clipboard_copy(
    mode: ClipboardMode,
    write: impl FnOnce() -> std::result::Result<(), String>,
) -> ClipboardCopyAttempt {
    if mode == ClipboardMode::Terminal {
        return ClipboardCopyAttempt::SendToTerminal { system_error: None };
    }
    match write() {
        Ok(()) => ClipboardCopyAttempt::SystemWritten,
        Err(error) => mode.system_write_failed(error),
    }
}

#[cfg(target_os = "linux")]
impl SystemClipboard {
    fn write_text(&self, text: &str) -> std::result::Result<(), String> {
        // The helpers keep their clipboard ownership even after Vanora exits.
        let tools = clipboard_fallback_tools();
        match write_clipboard_with_tools(&tools, text, run_clipboard_tool) {
            Ok(()) => Ok(()),
            Err(helper_error) => self
                .write_native(text)
                .map_err(|arboard_error| format!("{helper_error}; {arboard_error}")),
        }
    }

    fn write_native(&self, text: &str) -> std::result::Result<(), String> {
        let mut owner = self
            .native
            .lock()
            .map_err(|_| "could not lock the native clipboard".to_owned())?;
        if let Some(clipboard) = owner.as_mut() {
            clipboard
                .set_text(text.to_owned())
                .map_err(|error| error.to_string())
        } else {
            *owner = Some(open_and_write_clipboard(text)?);
            Ok(())
        }
    }
}

#[cfg(not(target_os = "linux"))]
impl SystemClipboard {
    fn write_text(&self, text: &str) -> std::result::Result<(), String> {
        match open_and_write_clipboard(text) {
            Ok(_) => Ok(()),
            Err(arboard_error) => {
                let tools = clipboard_fallback_tools();
                write_clipboard_with_tools(&tools, text, run_clipboard_tool)
                    .map_err(|fallback_error| format!("{arboard_error}; {fallback_error}"))
            }
        }
    }
}

/// How OSC 52 is framed so it reaches the outer terminal: GNU screen swallows a
/// bare OSC 52 and expects a DCS passthrough payload, while tmux parses bare
/// OSC 52 natively via its default `set-clipboard` (`external`) and drops DCS
/// passthrough under tmux >= 3.3's default `allow-passthrough off`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Osc52Transport {
    Terminal,
    Tmux,
    Screen,
}

/// Picks the OSC 52 transport from the `$TMUX` and `$STY` multiplexer markers.
/// Keeping `Tmux` distinct ensures an inherited `$STY` inside tmux never wraps
/// the payload in GNU screen's DCS passthrough.
fn osc52_transport(in_tmux: bool, in_screen: bool) -> Osc52Transport {
    if in_tmux {
        Osc52Transport::Tmux
    } else if in_screen {
        Osc52Transport::Screen
    } else {
        Osc52Transport::Terminal
    }
}

fn terminal_osc52_transport() -> Osc52Transport {
    osc52_transport(env::var_os("TMUX").is_some(), env::var_os("STY").is_some())
}

/// Encodes `text` as an OSC 52 clipboard write in the framing `transport`
/// needs. Both direct terminals and tmux take a bare OSC 52 sequence (handled
/// by tmux's default `set-clipboard` without requiring `allow-passthrough on`),
/// while GNU screen forwards a DCS passthrough payload verbatim.
fn osc52_sequence(transport: Osc52Transport, text: &str) -> String {
    let encoded = STANDARD.encode(text.as_bytes());
    match transport {
        Osc52Transport::Terminal | Osc52Transport::Tmux => format!("\x1b]52;c;{encoded}\x07"),
        Osc52Transport::Screen => format!("\x1bP\x1b]52;c;{encoded}\x07\x1b\\"),
    }
}

/// The offset [`MAX_OSC52_TEXT_BYTES`] falls back to so it never splits a UTF-8
/// character, or `None` when `text` already fits.
fn osc52_text_limit(text: &str) -> Option<usize> {
    if text.len() <= MAX_OSC52_TEXT_BYTES {
        return None;
    }
    let mut end = MAX_OSC52_TEXT_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    Some(end)
}

/// Writes one OSC 52 sequence and flushes it, so the copy reaches the terminal
/// before the next frame repaints. The text is clipped so its base64 payload
/// stays within [`MAX_OSC52_ENCODED_BYTES`], because a terminal drops a longer
/// sequence; the flag says whether that clipping happened.
fn write_osc52_to(
    writer: &mut impl Write,
    transport: Osc52Transport,
    text: &str,
) -> std::result::Result<bool, String> {
    let (text, truncated) = match osc52_text_limit(text) {
        Some(end) => (&text[..end], true),
        None => (text, false),
    };
    writer
        .write_all(osc52_sequence(transport, text).as_bytes())
        .and_then(|()| writer.flush())
        .map(|()| truncated)
        .map_err(|error| format!("OSC 52 clipboard write failed: {error}"))
}

/// Sends a clipboard write to the terminal through OSC 52.
/// The flag reports whether the encoded payload had to be clipped again.
fn write_osc52_clipboard(text: &str) -> std::result::Result<bool, String> {
    write_osc52_to(&mut io::stdout().lock(), terminal_osc52_transport(), text)
}

/// Plan approval choices in panel order, paired with their panel label.
pub(crate) const PLAN_APPROVAL_CHOICES: [(PlanDecision, &str); 3] = [
    (PlanDecision::Execute, "Execute the plan"),
    (PlanDecision::KeepPlanning, "Keep planning"),
    (PlanDecision::Deny, "Deny the plan"),
];

pub(crate) fn plan_approval_decision(choice: usize) -> PlanDecision {
    PLAN_APPROVAL_CHOICES[choice.min(PLAN_APPROVAL_CHOICES.len() - 1)].0
}

pub(crate) fn current_question_key(app: &App) -> Option<InteractionKey> {
    if app.state != RunState::AwaitingInteraction {
        return None;
    }
    app.current_interaction()
        .filter(|request| matches!(request.kind(), InteractionKind::Question { .. }))
        .map(UiInteractionRequest::key)
}

pub(crate) fn prompt_paste_target_available(app: &App) -> bool {
    matches!(app.state, RunState::Editing | RunState::Running)
        && app.current_interaction().is_none()
        && !app.has_pending_session_operation()
        && prompt_editor_active(app)
}

pub(crate) fn clipboard_paste_target(app: &App) -> Option<ClipboardPasteTarget> {
    use BracketedPasteTarget as Target;

    if app.feedback_focused {
        return None;
    }
    let target = bracketed_paste_target(app);
    match target {
        Target::Ignored => None,
        Target::GoalEditor => Some(ClipboardPasteTarget::GoalEditor(
            app.goal_editor.as_ref()?.goal_id,
        )),
        Target::HistorySearch | Target::Search | Target::HostPath | Target::LanInvitation => {
            Some(ClipboardPasteTarget::Editor(target))
        }
        _ if app.is_view_only() => None,
        Target::Login => login::paste_focus(app).map(ClipboardPasteTarget::Login),
        Target::ImSetup => im_setup::paste_focus(app).map(ClipboardPasteTarget::ImSetup),
        Target::Interaction => Some(ClipboardPasteTarget::Question {
            interaction: current_question_key(app)?,
            index: app.ask_form.current,
        }),
        Target::SessionPicker => Some(
            app.session_picker
                .as_ref()?
                .rename
                .as_ref()
                .map_or(ClipboardPasteTarget::Editor(target), |rename| {
                    ClipboardPasteTarget::SessionRename(rename.session_id)
                }),
        ),
        Target::Prompt => Some(ClipboardPasteTarget::Prompt),
        _ => Some(ClipboardPasteTarget::Editor(target)),
    }
}

pub(crate) fn choose_clipboard_payload(
    image: Option<Vec<u8>>,
    text: Option<String>,
) -> ClipboardPayload {
    if let Some(image) = image {
        return ClipboardPayload::Image(image);
    }
    match text.filter(|text| !text.is_empty()) {
        Some(text) => ClipboardPayload::Text(text),
        None => ClipboardPayload::Empty,
    }
}

fn read_clipboard_payload(allow_image: bool) -> ClipboardPayload {
    let mut clipboard = match arboard::Clipboard::new() {
        Ok(clipboard) => clipboard,
        Err(error) => {
            return ClipboardPayload::Error(format!(
                "Could not open the system clipboard: {}",
                sanitize_terminal_text(&error.to_string())
            ));
        }
    };
    let image = if allow_image {
        match clipboard.get_image() {
            Ok(image) => match clipboard_image_png(image) {
                Ok(png) => Some(png),
                Err(error) => {
                    return ClipboardPayload::Error(format!(
                        "Could not read the clipboard image: {}",
                        sanitize_terminal_text(&format!("{error:#}"))
                    ));
                }
            },
            Err(_) => None,
        }
    } else {
        None
    };
    let text = clipboard
        .get_text()
        .ok()
        .filter(|text| !text.is_empty())
        .map(|text| normalize_bracketed_paste(&text));
    choose_clipboard_payload(image, text)
}

pub(crate) fn apply_clipboard_paste(
    app: &mut App,
    target: ClipboardPasteTarget,
    payload: ClipboardPayload,
) -> bool {
    if clipboard_paste_target(app).as_ref() != Some(&target) {
        app.status = "The input changed before the clipboard paste completed".to_owned();
        return false;
    }
    match payload {
        ClipboardPayload::Image(png) => {
            if app.block_images {
                app.status = "Clipboard images are disabled by the blockImages setting".to_owned();
                return false;
            }
            if target != ClipboardPasteTarget::Prompt {
                app.status = "Clipboard images can only be attached to a prompt".to_owned();
                return false;
            }
            attach_clipboard_image(app, png)
        }
        ClipboardPayload::Text(text) => {
            let text = normalize_bracketed_paste(&text);
            if text.is_empty() {
                app.status = "Clipboard is empty or contains no supported text or image".to_owned();
                return false;
            }
            if target == ClipboardPasteTarget::Prompt {
                if let Some(attached) = attach_pasted_image_path(app, &text) {
                    return attached;
                }
                app.insert_prompt_paste(&text);
                app.pending_paste_autocomplete = true;
                app.status = "Pasted clipboard text".to_owned();
                return true;
            }
            app.status = "Pasted clipboard text".to_owned();
            route_bracketed_paste(app, &text)
        }
        ClipboardPayload::Empty => {
            app.status = "Clipboard is empty or contains no supported text or image".to_owned();
            false
        }
        ClipboardPayload::Error(message) => {
            app.status = sanitize_terminal_text(&message);
            false
        }
    }
}

fn spawn_clipboard_paste(
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    tab_id: usize,
    target: ClipboardPasteTarget,
    focus_version: u64,
) {
    let event_tx = event_tx.clone();
    let allow_image = target == ClipboardPasteTarget::Prompt;
    tokio::spawn(async move {
        let payload = tokio::task::spawn_blocking(move || read_clipboard_payload(allow_image))
            .await
            .unwrap_or_else(|error| {
                ClipboardPayload::Error(format!("Clipboard read task failed: {error}"))
            });
        let _ = event_tx.send((
            tab_id,
            UiEvent::ClipboardPasteFinished {
                target,
                focus_version,
                payload,
            },
        ));
    });
}

pub(crate) const TERMINAL_PASTE_HINT: &str =
    "Use your terminal's Paste shortcut (Ctrl+Shift+V / Shift+Insert) to paste text";

/// Resolves the paste target and reports the next step before any clipboard I/O.
fn clipboard_paste_request(app: &mut App, mode: ClipboardMode) -> Option<ClipboardPasteTarget> {
    match clipboard_paste_target(app) {
        Some(_) if mode == ClipboardMode::Terminal => {
            app.status = TERMINAL_PASTE_HINT.to_owned();
            if app.history_search.is_some() || app.plugin_panel.is_some() {
                app.set_flash(TERMINAL_PASTE_HINT, Duration::from_secs(4));
            }
            None
        }
        Some(target) => {
            app.status = "Reading clipboard…".to_owned();
            Some(target)
        }
        None => {
            app.status =
                "Clipboard paste is available while editing or answering a question".to_owned();
            None
        }
    }
}

/// Starts the clipboard paste that the Ctrl+V action and a right click both run.
pub(crate) fn request_clipboard_paste(
    app: &mut App,
    tab_id: usize,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    if let Some(target) = clipboard_paste_request(app, clipboard_mode(|name| env::var_os(name))) {
        sync_clipboard_focus(app);
        app.clipboard_paste_focus = Some(target.clone());
        spawn_clipboard_paste(event_tx, tab_id, target, app.clipboard_focus_version);
    }
}

pub(crate) fn invalidate_clipboard_focus(app: &mut App) {
    if app.clipboard_paste_focus.take().is_some() {
        app.clipboard_focus_version = app.clipboard_focus_version.wrapping_add(1);
    }
}

pub(crate) fn sync_clipboard_focus(app: &mut App) {
    if app.clipboard_paste_focus.is_some()
        && app.clipboard_paste_focus != clipboard_paste_target(app)
    {
        invalidate_clipboard_focus(app);
    }
}

pub(crate) fn sync_clipboard_tab(tabs: &mut [Tab], active: usize, previous: &mut usize) {
    let Some(active) = tabs.get(active).map(|tab| tab.id) else {
        return;
    };
    if active != *previous {
        if let Some(tab) = tabs.iter_mut().find(|tab| tab.id == *previous) {
            invalidate_clipboard_focus(&mut tab.app);
            tab.app.feedback_focused = false;
        }
        *previous = active;
    }
}

/// Dispatches clipboard gestures before the foreground widget consumes the event.
/// Returns whether it handled the event, and whether a paste edited the composer.
pub(crate) fn handle_clipboard_event(
    tab: &mut Tab,
    event: &Event,
    rows: &DrawnRows,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) -> Option<bool> {
    let tab_id = tab.id;
    let app = &mut tab.app;
    match event {
        Event::Paste(text) => {
            app.prompt_selection = None;
            return Some(!app.feedback_focused && route_bracketed_paste(app, text));
        }
        Event::Mouse(mouse)
            if matches!(
                mouse.kind,
                MouseEventKind::Down(MouseButton::Left | MouseButton::Right)
            ) =>
        {
            if let Some(feedback) = rows.feedback.as_ref().filter(|feedback| {
                feedback.tab_id == tab_id
                    && feedback
                        .area
                        .contains(ratatui::layout::Position::new(mouse.column, mouse.row))
            }) {
                focus_feedback(app);
                if mouse.kind == MouseEventKind::Down(MouseButton::Right) {
                    copy_feedback(feedback, tab_id, event_tx);
                }
                return Some(false);
            }
            app.feedback_focused = false;
            if mouse.kind != MouseEventKind::Down(MouseButton::Right) {
                return None;
            }
            if clipboard_selection_available(app)
                && let Some((text, status)) = conversation::take_selection_copy(app, rows)
            {
                app.status = status.to_owned();
                spawn_clipboard_copy(
                    event_tx,
                    tab_id,
                    text,
                    false,
                    ClipboardCopySource::TranscriptSelection,
                );
            } else if clipboard_paste_target(app).is_some() {
                app.prompt_selection = None;
                if std::env::var("TERM_PROGRAM")
                    .is_ok_and(|value| value.eq_ignore_ascii_case("vscode"))
                {
                    app.status = TERMINAL_PASTE_HINT.to_owned();
                } else {
                    request_clipboard_paste(app, tab_id, event_tx);
                }
            } else {
                return None;
            }
            return Some(false);
        }
        Event::Key(key)
            if key.kind != KeyEventKind::Release
                && handle_clipboard_key(tab, key, rows, event_tx) =>
        {
            return Some(false);
        }
        _ => {}
    }
    None
}

fn handle_clipboard_key(
    tab: &mut Tab,
    key: &KeyEvent,
    rows: &DrawnRows,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) -> bool {
    let tab_id = tab.id;
    let app = &mut tab.app;
    let keymap = app.keymap.current();
    if [keymap::TAB_NEW, keymap::TAB_CLOSE]
        .iter()
        .any(|action| keymap.matches(key, action))
    {
        return false;
    }
    let copy_input = keymap.matches(key, keymap::INPUT_COPY);
    let copy_message = keymap.matches(key, keymap::MESSAGE_COPY);
    let feedback = rows.feedback.as_ref().filter(|hit| hit.tab_id == tab_id);
    if keymap.matches(key, keymap::FOCUS_FEEDBACK) && feedback.is_some() {
        if app.feedback_focused {
            app.feedback_focused = false;
        } else {
            focus_feedback(app);
        }
        return true;
    }
    if app.feedback_focused {
        if (copy_input || copy_message)
            && let Some(feedback) = feedback
        {
            copy_feedback(feedback, tab_id, event_tx);
            return true;
        }
        if keymap.matches(key, keymap::CLIPBOARD_PASTE_IMAGE) {
            return true;
        }
        app.feedback_focused = false;
        if key.code == KeyCode::Esc {
            return true;
        }
    }
    if app.scoped_models_editor.is_some() && keymap.matches(key, keymap::MODELS_CLEAR_ALL) {
        return false;
    }
    if keymap.matches(key, keymap::CLIPBOARD_PASTE_IMAGE) && clipboard_paste_target(app).is_some() {
        app.prompt_selection = None;
        request_clipboard_paste(app, tab_id, event_tx);
        return true;
    }
    if !(copy_input || copy_message) {
        return false;
    }
    if clipboard_selection_available(app)
        && let Some((text, status)) = conversation::take_selection_copy(app, rows)
    {
        app.status = status.to_owned();
        spawn_clipboard_copy(
            event_tx,
            tab_id,
            text,
            false,
            ClipboardCopySource::TranscriptSelection,
        );
        return true;
    }
    if copy_focused_input(app, tab_id, event_tx) {
        return true;
    }
    if prompt_editor_active(app) {
        if copy_input {
            handle_prompt_input_copy(app, tab_id, event_tx);
        } else {
            copy_tab_last_assistant(tab, "/copy", event_tx);
        }
        return true;
    }
    false
}

fn clipboard_selection_available(app: &App) -> bool {
    !app.transcript_overlay_blocks_selection()
        && !trust_prompt::workspace_dialog_open(app)
        && app.history_search.is_none()
        && app.plugin_panel.is_none()
        && !tui_plugins::is_open(app)
}

fn focus_feedback(app: &mut App) {
    app.feedback_focused = true;
    invalidate_clipboard_focus(app);
    app.pending_selection_copy = None;
    app.prompt_selection = None;
    app.transcript_selection = None;
    app.transcript_autoscroll = None;
    app.card_selection = None;
    app.band_path_selection = None;
}

fn copy_feedback(
    feedback: &feedback::FeedbackHit,
    tab_id: usize,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    spawn_clipboard_copy(
        event_tx,
        tab_id,
        feedback.text.clone(),
        false,
        ClipboardCopySource::Feedback,
    );
}

fn copy_focused_input(
    app: &mut App,
    tab_id: usize,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) -> bool {
    if let Some((subject, value)) = focused_clipboard_text(app) {
        if value.is_empty() {
            app.status = "The field is empty · nothing to copy".to_owned();
        } else {
            spawn_clipboard_copy(
                event_tx,
                tab_id,
                value.into_owned(),
                false,
                ClipboardCopySource::Editor(subject),
            );
        }
        return true;
    }
    false
}

/// Applies the clipboard limit to one copy request. Every source — assistant
/// message, prompt input, and transcript selection — passes through here, so no
/// copy can hand a backend an unbounded payload.
fn clipboard_copy_request(mut text: String, truncated: bool) -> (String, bool) {
    let clipped = truncate_clipboard_text(&mut text);
    (text, truncated || clipped)
}

/// Sends an OSC 52 write when the system clipboard was skipped or unavailable and reports the
/// copy outcome. The terminal can accept or discard the sequence according to its settings.
pub(crate) fn clipboard_copy_outcome(
    subject: &str,
    text: &str,
    truncated: bool,
    attempt: ClipboardCopyAttempt,
) -> (String, ClipboardCopyDelivery) {
    finish_clipboard_copy(subject, text, truncated, attempt, write_osc52_clipboard)
}

fn finish_clipboard_copy(
    subject: &str,
    text: &str,
    truncated: bool,
    attempt: ClipboardCopyAttempt,
    write_terminal: impl FnOnce(&str) -> std::result::Result<bool, String>,
) -> (String, ClipboardCopyDelivery) {
    let truncation = |clipped: bool| {
        if truncated || clipped {
            " (truncated)"
        } else {
            ""
        }
    };
    let error = match attempt {
        ClipboardCopyAttempt::SystemWritten => {
            return (
                format!(
                    "Copied {subject} to the system clipboard{}",
                    truncation(false)
                ),
                ClipboardCopyDelivery::System,
            );
        }
        ClipboardCopyAttempt::SendToTerminal { system_error } => match write_terminal(text) {
            Ok(clipped) => {
                return (
                    format!(
                        "Sent {subject} to the terminal clipboard (OSC 52){}",
                        truncation(clipped)
                    ),
                    ClipboardCopyDelivery::Terminal,
                );
            }
            Err(terminal_error) => match system_error {
                Some(system_error) => {
                    format!("system clipboard unavailable ({system_error}); {terminal_error}")
                }
                None => terminal_error,
            },
        },
        ClipboardCopyAttempt::Failed(error) => error,
    };
    (
        format!("Could not copy the {subject}: {error}"),
        ClipboardCopyDelivery::Failed,
    )
}

pub(crate) fn copy_text_to_clipboard_with_delivery(
    subject: &str,
    text: &str,
) -> (String, ClipboardCopyDelivery) {
    let (text, truncated) = clipboard_copy_request(text.to_owned(), false);
    let mode = clipboard_mode(|name| env::var_os(name));
    let attempt = try_system_clipboard_copy(mode, || SystemClipboard::acquire().write_text(&text));
    clipboard_copy_outcome(subject, &text, truncated, attempt)
}

pub(crate) fn spawn_clipboard_copy(
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    tab_id: usize,
    text: String,
    truncated: bool,
    source: ClipboardCopySource,
) {
    let (text, truncated) = clipboard_copy_request(text, truncated);
    let event_tx = event_tx.clone();
    let mode = clipboard_mode(|name| env::var_os(name));
    let clipboard = SystemClipboard::acquire();
    tokio::spawn(async move {
        let attempt = if mode == ClipboardMode::Terminal {
            ClipboardCopyAttempt::SendToTerminal { system_error: None }
        } else {
            let write_text = text.clone();
            tokio::task::spawn_blocking(move || {
                try_system_clipboard_copy(mode, || clipboard.write_text(&write_text))
            })
            .await
            .unwrap_or_else(|error| {
                mode.system_write_failed(format!("Clipboard write task failed: {error}"))
            })
        };
        let _ = event_tx.send((
            tab_id,
            UiEvent::ClipboardCopyFinished {
                text,
                truncated,
                attempt,
                source,
            },
        ));
    });
}

fn clipboard_image_png(image: arboard::ImageData<'_>) -> Result<Vec<u8>> {
    let width = u32::try_from(image.width).context("clipboard image width")?;
    let height = u32::try_from(image.height).context("clipboard image height")?;
    let rgba = image::RgbaImage::from_raw(width, height, image.bytes.into_owned())
        .context("clipboard image data is not RGBA")?;
    let mut png = Vec::new();
    image::DynamicImage::ImageRgba8(rgba)
        .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
        .context("encode clipboard image")?;
    Ok(png)
}

/// Returns the attachment outcome for a pasted image file and leaves other addresses to text paste.
pub(crate) fn attach_pasted_image_path(app: &mut App, text: &str) -> Option<bool> {
    let path = pasted_image_path(text)?;
    if app.block_images {
        app.status = "Clipboard images are disabled by the blockImages setting".to_owned();
        return Some(false);
    }
    Some(match read_prompt_image_file(&path) {
        Ok(bytes) => attach_clipboard_image(app, bytes),
        Err(error) => {
            app.status = format!(
                "Could not attach the clipboard image: {}",
                sanitize_terminal_text(&format!("{error:#}"))
            );
            false
        }
    })
}

fn attach_clipboard_image(app: &mut App, bytes: Vec<u8>) -> bool {
    if app.pending_images.len() >= MAX_PROMPT_IMAGES {
        app.status = format!("At most {MAX_PROMPT_IMAGES} images can be attached to one prompt");
        return false;
    }
    let total_source_bytes = app.pending_image_source_bytes.saturating_add(bytes.len());
    if total_source_bytes > MAX_PROMPT_IMAGE_SOURCE_BYTES {
        app.status = format!(
            "Attached images exceed the {} MiB combined source limit",
            MAX_PROMPT_IMAGE_SOURCE_BYTES / (1024 * 1024)
        );
        return false;
    }
    match RawImageContent::from_image_bytes(&bytes) {
        Ok(image) => {
            app.pending_images.push(image);
            app.pending_image_source_bytes = total_source_bytes;
            app.status = format!(
                "Pasted image from clipboard · {} image(s) ready for the next prompt",
                app.pending_images.len()
            );
            true
        }
        Err(error) => {
            app.status = format!(
                "Could not attach the clipboard image: {}",
                sanitize_terminal_text(&format!("{error:#}"))
            );
            false
        }
    }
}

pub(crate) fn copy_tab_last_assistant(
    tab: &mut Tab,
    prompt: &str,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) -> bool {
    handle_tui_copy_command(
        &mut tab.app,
        tab.session_reader.as_ref(),
        tab.remote_session_id.as_ref().map(|_| &tab.setting_tx),
        prompt,
        tab.id,
        event_tx,
    )
}

pub(crate) fn handle_tui_copy_command(
    app: &mut App,
    session_reader: Option<&SessionReadHandle>,
    remote: Option<&mpsc::UnboundedSender<SessionSettingRequest>>,
    prompt: &str,
    tab_id: usize,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) -> bool {
    if prompt.trim() != "/copy" {
        return false;
    }
    clear_submitted_command(app, prompt);
    if let Some(remote) = remote {
        app.status = if remote
            .send(SessionSettingRequest::CopyLastAssistant)
            .is_ok()
        {
            "Reading the last assistant message…".to_owned()
        } else {
            "Could not read the last message: connection closed".to_owned()
        };
        return true;
    }
    let cached_text = app.last_assistant_text.clone();
    let Some(reader) = session_reader else {
        if let Some(text) = cached_text.filter(|text| !text.trim().is_empty()) {
            app.status = "Copying last assistant message…".to_owned();
            finish_last_assistant_copy(event_tx, tab_id, Ok(Some(text)));
        } else {
            app.status = "No assistant message to copy".to_owned();
        }
        return true;
    };
    // The reader parses the whole session file for one message, so the read runs off
    // the event loop and the copy starts from the reply.
    let reader = reader.clone();
    let event_tx = event_tx.clone();
    app.status = "Reading the last assistant message…".to_owned();
    tokio::spawn(async move {
        let read = tokio::task::spawn_blocking(move || reader.load_last_assistant_text()).await;
        let result = match read {
            Ok(result) => result.map_err(|error| format!("{error:#}")),
            Err(error) => Err(format!("session reader task failed: {error}")),
        };
        let result = match result {
            Err(_) if cached_text.is_some() => Ok(cached_text),
            result => result,
        };
        finish_last_assistant_copy(&event_tx, tab_id, result);
    });
    true
}

pub(crate) fn finish_last_assistant_copy(
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    tab_id: usize,
    result: std::result::Result<Option<String>, String>,
) {
    match result {
        Ok(Some(mut text)) if !text.trim().is_empty() => {
            let truncated = truncate_clipboard_text(&mut text);
            spawn_clipboard_copy(
                event_tx,
                tab_id,
                text,
                truncated,
                ClipboardCopySource::AssistantMessage,
            );
        }
        result => {
            let _ = event_tx.send((
                tab_id,
                UiEvent::AssistantCopyUnavailable {
                    error: result.err(),
                },
            ));
        }
    }
}

pub(crate) fn handle_prompt_input_copy(
    app: &mut App,
    tab_id: usize,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    let mut text = app.expanded_prompt();
    if text.is_empty() {
        app.status = "Prompt input is empty · nothing to copy".to_owned();
        return;
    }
    let truncated = truncate_clipboard_text(&mut text);
    app.status = "Copying the whole prompt input…".to_owned();
    spawn_clipboard_copy(
        event_tx,
        tab_id,
        text,
        truncated,
        ClipboardCopySource::PromptInput,
    );
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TuiLogoutCommand {
    List,
    Provider(String),
}

/// Parse `/logout` and `/logout <provider>`.
pub(crate) fn parse_logout_command(prompt: &str) -> Option<Result<TuiLogoutCommand, String>> {
    let trimmed = prompt.trim();
    let argument = trimmed.strip_prefix("/logout")?;
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let argument = argument.trim();
    if argument.is_empty() {
        return Some(Ok(TuiLogoutCommand::List));
    }
    if argument.split_whitespace().count() > 1 {
        return Some(Err("Use /logout or /logout <provider>".to_owned()));
    }
    Some(Ok(TuiLogoutCommand::Provider(argument.to_owned())))
}

/// `/logout` removes a provider's stored credential from `auth.json`. The
/// running session keeps the auth it already resolved; new sessions need
/// `/login` again.
pub(crate) fn handle_tui_logout_command(app: &mut App, prompt: &str) -> bool {
    let Some(parsed) = parse_logout_command(prompt) else {
        return false;
    };
    if !login::credential_command_ready(app, prompt) {
        return true;
    }
    match parsed {
        Err(message) => app.status = message,
        Ok(TuiLogoutCommand::List) => login::open_logout(app),
        Ok(TuiLogoutCommand::Provider(reference)) => {
            let matches = vanora_core::match_login_provider(&reference);
            match matches.as_slice() {
                [] => {
                    app.status = format!("Unknown provider {:?}", sanitize_single_line(&reference))
                }
                [provider_id] => login::start_logout(app, (*provider_id).to_owned()),
                _ => {
                    app.status = format!(
                        "Provider {:?} is ambiguous: {}",
                        sanitize_single_line(&reference),
                        matches.join(", ")
                    )
                }
            }
        }
    }
    app.follow_output();
    true
}

/// Writes the frame's transcript rows and session identity to the debug log, the way pi's
/// `/debug` command does.
pub(crate) fn debug_log_contents(app: &App, width: u16, height: u16) -> String {
    let rows: Vec<&str> = app.last_transcript_text.lines().collect();
    let mut output = format!(
        "Debug output at {} ms\nTerminal: {width}x{height}\nTotal lines: {}\n\n=== All rendered lines with visible widths ===\n",
        unix_now_ms(),
        rows.len()
    );
    for (index, row) in rows.iter().enumerate() {
        let escaped = serde_json::to_string(row).unwrap_or_else(|_| "\"\"".to_owned());
        output.push_str(&format!("[{index}] (w={}) {escaped}\n", display_width(row)));
    }
    output.push_str("\n=== Session ===\n");
    if let Some(model) = app.current_model_value.as_deref() {
        output.push_str(&format!("Model: {model}\n"));
    }
    output.push_str(&format!("State: {:?}\n", app.state));
    output
}

fn write_debug_log(
    path: &std::path::Path,
    app: &App,
    width: u16,
    height: u16,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    staged.write_all(debug_log_contents(app, width, height).as_bytes())?;
    staged.persist(path)?;
    Ok(())
}

pub(crate) fn handle_tui_debug_command(app: &mut App, prompt: &str) -> bool {
    if prompt.trim() != "/debug" {
        return false;
    }
    app.debug_log_pending = true;
    clear_submitted_command(app, prompt);
    true
}

pub(crate) fn finish_tui_debug_log(app: &mut App, width: u16, height: u16) {
    let path = match user_config_dir() {
        Ok(directory) => directory.join("vanora-debug.log"),
        Err(error) => {
            app.status = format!(
                "Could not locate the debug log: {}",
                sanitize_terminal_text(&format!("{error:#}"))
            );
            return;
        }
    };
    match write_debug_log(&path, app, width, height) {
        Ok(()) => {
            app.status = format!("Debug log written: {}", path.display());
        }
        Err(error) => {
            app.status = format!(
                "Could not write the debug log: {}",
                sanitize_terminal_text(&error.to_string())
            );
        }
    }
}

pub(crate) fn handle_tui_hotkeys_command(app: &mut App, prompt: &str) -> bool {
    if prompt.trim() != "/hotkeys" {
        return false;
    }
    app.finish_assistant_markdown();
    app.transcript.push('\n');
    app.transcript.begin_markdown();
    let keymap = app.keymap.current();
    app.transcript.push_str(&hotkeys_markdown(&keymap));
    app.transcript.end_markdown();
    app.transcript.push('\n');
    app.status = "Keyboard Shortcuts".to_owned();
    app.follow_output();
    clear_submitted_command(app, prompt);
    true
}

/// Pi renders `/hotkeys` as a `Keyboard Shortcuts` panel of Markdown tables:
/// one per keymap section, listing only the actions the current keymap binds.
/// Vanora registers no extension shortcuts, so there is no `Extensions` table.
fn hotkeys_markdown(keymap: &keymap::Keymap) -> String {
    let mut markdown = String::from("### Keyboard Shortcuts\n\n");
    for group in keymap::hotkey_groups(keymap) {
        markdown.push_str(&format!(
            "**{}**\n\n| Key | Action |\n| --- | --- |\n",
            group.section.title()
        ));
        for entry in group.entries {
            markdown.push_str(&format!(
                "| `{}` | {} |\n",
                markdown_table_cell(&entry.keys),
                markdown_table_cell(entry.description)
            ));
        }
        markdown.push('\n');
    }
    markdown
}

/// A literal `|` would end the Markdown table cell early.
fn markdown_table_cell(text: &str) -> String {
    text.replace('|', "\\|")
}

pub(crate) fn handle_tui_trust_command(app: &mut App, settings_path: &Path, prompt: &str) -> bool {
    let trimmed = prompt.trim();
    let Some(argument) = trimmed.strip_prefix("/trust") else {
        return false;
    };
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return false;
    }
    if !argument.trim().is_empty() {
        app.status = "Use /trust without arguments".to_owned();
        clear_submitted_command(app, prompt);
        return true;
    }
    let Some(workspace) = app.workspace_root.as_deref() else {
        app.status = "No project workspace to trust".to_owned();
        clear_submitted_command(app, prompt);
        return true;
    };
    let workspace = workspace.to_path_buf();
    match vanora_core::plugins::project_plugin_trust(&workspace, settings_path) {
        Ok(snapshot) => open_project_plugin_trust_picker(app, workspace, snapshot),
        Err(error) => {
            app.status = format!(
                "Could not read project trust: {}",
                sanitize_terminal_text(&format!("{error:#}"))
            );
        }
    }
    clear_submitted_command(app, prompt);
    true
}

pub(crate) fn open_project_plugin_trust_picker(
    app: &mut App,
    workspace: PathBuf,
    snapshot: vanora_protocol::ProjectPluginTrust,
) {
    if snapshot.plugins.is_empty() {
        app.status = "No project plugins to trust".to_owned();
        return;
    }
    let mut picker = TrustPicker::new(workspace, snapshot.plugins, &snapshot.trusted);
    picker.signatures = snapshot.signatures;
    app.trust_picker = Some(picker);
    app.scroll_from_bottom = 0;
}

pub(crate) fn request_remote_project_plugin_trust(
    tab: &mut Tab,
    client: &RemoteServerClient,
    update: Option<vanora_protocol::ProjectPluginTrustUpdate>,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    let Some(session_id) = tab.remote_session_id.clone() else {
        tab.app.status = "Core session is unavailable".to_owned();
        return;
    };
    tab.app.status = if update.is_some() {
        "Saving Core project trust…".to_owned()
    } else {
        "Reading Core project trust…".to_owned()
    };
    let tab_id = tab.id;
    let client = client.clone();
    let event_tx = event_tx.clone();
    tokio::spawn(async move {
        let event = if let Some(update) = update {
            let result = client
                .update_project_plugin_trust(&session_id, &update)
                .await
                .map_err(|error| {
                    if error
                        .downcast_ref::<vanora_client::RemoteServerHttpError>()
                        .and_then(|error| error.code())
                        == Some(vanora_client::RemoteServerHttpErrorCode::ProjectPluginTrustChanged)
                    {
                        "Core project plugins changed. Open /trust to review them again".to_owned()
                    } else {
                        format!("{error:#}")
                    }
                });
            UiEvent::RemoteProjectPluginTrustSaved {
                trusted: update.trusted,
                result,
            }
        } else {
            let result = client
                .project_plugin_trust(&session_id)
                .await
                .map_err(|error| format!("{error:#}"));
            UiEvent::RemoteProjectPluginTrustLoaded(result)
        };
        let _ = event_tx.send((tab_id, event));
    });
}

const SANDBOX_USAGE: &str = "Usage: /sandbox [status|install [--from EXE]|reinstall [--from EXE]|upgrade [--from EXE]|uninstall|sync|suggest [add]|trust]";

/// What `/sandbox` was asked to do.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum SandboxAction {
    Status,
    Install {
        operation: vanora_core::sandbox_admin::InstallOperation,
        source: Option<PathBuf>,
    },
    Uninstall,
    Sync,
    Suggest {
        add: bool,
    },
    Trust,
}

impl SandboxAction {
    pub(crate) fn parse(argument: &str) -> std::result::Result<Self, String> {
        use vanora_core::sandbox_admin::InstallOperation;
        let argument = argument.trim();
        let (command, options) = argument
            .split_once(char::is_whitespace)
            .unwrap_or((argument, ""));
        if let Some(operation) = InstallOperation::parse(command) {
            let source = if options.is_empty() {
                None
            } else {
                let source = options
                    .trim_start()
                    .strip_prefix("--from")
                    .and_then(|rest| rest.strip_prefix(char::is_whitespace))
                    .map(str::trim)
                    .ok_or_else(|| SANDBOX_USAGE.to_owned())?;
                let path = source
                    .strip_prefix('"')
                    .and_then(|path| path.strip_suffix('"'))
                    .unwrap_or(source);
                if path.is_empty() || path.contains(['"', '\r', '\n']) {
                    return Err(SANDBOX_USAGE.to_owned());
                }
                Some(PathBuf::from(path))
            };
            return Ok(Self::Install { operation, source });
        }
        let words = argument.split_whitespace().collect::<Vec<_>>();
        Ok(match words.as_slice() {
            [] | ["status"] => Self::Status,
            ["uninstall"] => Self::Uninstall,
            ["sync"] => Self::Sync,
            ["suggest"] => Self::Suggest { add: false },
            ["suggest", "add"] => Self::Suggest { add: true },
            ["trust"] => Self::Trust,
            _ => return Err(SANDBOX_USAGE.to_owned()),
        })
    }

    fn host_subcommand(&self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Install { operation, .. } => operation.as_str(),
            Self::Uninstall => "uninstall",
            Self::Sync => "sync",
            Self::Suggest { add: false } => "suggest",
            Self::Suggest { add: true } => "suggest --add",
            Self::Trust => "trust",
        }
    }

    fn pending_status(&self) -> String {
        match self {
            Self::Status => "Checking the sandbox…".to_owned(),
            Self::Install { operation, .. } => format!("Sandbox {}: starting…", operation.as_str()),
            Self::Uninstall => "Removing the sandbox…".to_owned(),
            Self::Sync => "Granting the sandbox access to the tool roots…".to_owned(),
            Self::Suggest { .. } => "Looking for tool folders on PATH…".to_owned(),
            Self::Trust => "Trusting this repository for sandboxed git…".to_owned(),
        }
    }
}

/// Show the Core host's sandbox status. Management commands run through the
/// host's interactive entry point for operations such as Windows elevation.
pub(crate) fn handle_tui_sandbox_command(
    app: &mut App,
    tab_id: usize,
    remote: Option<(&RemoteServerClient, &str)>,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    prompt: &str,
) -> bool {
    let trimmed = prompt.trim();
    let Some(argument) = trimmed.strip_prefix("/sandbox") else {
        return false;
    };
    if !argument.is_empty() && !argument.starts_with(char::is_whitespace) {
        return false;
    }
    let action = match SandboxAction::parse(argument) {
        Ok(action) => action,
        Err(usage) => {
            app.status = usage;
            clear_submitted_command(app, prompt);
            return true;
        }
    };
    if app.sandbox_command_pending {
        app.status = "A /sandbox command is already running".to_owned();
        return true;
    }
    if app.remote_access.is_some() || remote.is_some() {
        clear_submitted_command(app, prompt);
        if app
            .remote_access
            .as_ref()
            .and_then(RemoteAccess::session_id)
            .is_some()
        {
            app.status = "Sandbox host status requires owner or paired-device access".to_owned();
        } else if action != SandboxAction::Status {
            app.status = format!(
                "Run `vanora sandbox {}` in the workspace on the connected Core host",
                action.host_subcommand(),
            );
        } else if let Some((client, session_id)) = remote {
            app.sandbox_command_pending = true;
            app.status = action.pending_status();
            let client = client.clone();
            let session_id = session_id.to_owned();
            let event_tx = event_tx.clone();
            tokio::spawn(async move {
                let (markdown, status) = match client.sandbox_host_status(&session_id).await {
                    Ok(report) => (Some(report.markdown), report.headline),
                    Err(error) => (
                        None,
                        format!("Could not read the Core host's sandbox status: {error:#}"),
                    ),
                };
                let _ =
                    event_tx.send((tab_id, UiEvent::SandboxCommandFinished { markdown, status }));
            });
        } else {
            app.status = "No connected Core session for /sandbox".to_owned();
        }
        return true;
    }
    let workspace = app
        .workspace_root
        .clone()
        .or_else(|| std::env::current_dir().ok());
    if workspace.is_none() && matches!(action, SandboxAction::Status | SandboxAction::Trust) {
        app.status = "No workspace folder for /sandbox".to_owned();
        clear_submitted_command(app, prompt);
        return true;
    }
    app.sandbox_command_pending = true;
    app.status = action.pending_status();
    clear_submitted_command(app, prompt);
    let event_tx = event_tx.clone();
    tokio::spawn(async move {
        let (markdown, status) = run_sandbox_action(action, workspace, tab_id, &event_tx).await;
        let _ = event_tx.send((tab_id, UiEvent::SandboxCommandFinished { markdown, status }));
    });
    true
}

/// Runs `action` and returns the Markdown for the transcript and the status
/// line.
async fn run_sandbox_action(
    action: SandboxAction,
    workspace: Option<PathBuf>,
    tab_id: usize,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) -> (Option<String>, String) {
    use vanora_core::sandbox_admin::{SandboxAdmin, tool_root_changes};

    const COMMAND: &str = "/sandbox";
    let failure = |what: &str, error: anyhow::Error| {
        (
            Some(format!("**{what} failed**\n\n```text\n{error:#}\n```")),
            format!("{what} failed"),
        )
    };
    let admin = match SandboxAdmin::from_environment() {
        Ok(admin) => admin,
        Err(error) => return failure("Reading the sandbox settings", error),
    };
    let progress_tx = event_tx.clone();
    let mut progress = move |message: &str| {
        let _ = progress_tx.send((tab_id, UiEvent::SandboxCommandProgress(message.to_owned())));
    };
    match action {
        SandboxAction::Status => {
            let report = admin
                .status(workspace.as_deref().expect("status workspace"))
                .await
                .report(COMMAND);
            (Some(report.markdown), report.headline)
        }
        SandboxAction::Install { operation, source } => {
            match admin
                .install_from(operation, None, source.as_deref(), &mut progress)
                .await
            {
                Ok(report) => (
                    Some(format!(
                        "{}\n\nOpen the project you want to use. A session whose shell was blocked retries the sandbox on its next prompt.",
                        report.summary()
                    )),
                    format!("Sandbox {} finished", operation.as_str()),
                ),
                Err(error) => failure(&format!("Sandbox {}", operation.as_str()), error),
            }
        }
        SandboxAction::Uninstall => match admin.uninstall(&mut progress).await {
            Ok(()) => (
                Some(format!(
                    "The sandbox service and account were removed. `{}` was kept; delete it to forget the sandbox settings.",
                    admin.settings_file().display()
                )),
                "Sandbox removed".to_owned(),
            ),
            Err(error) => failure("Sandbox uninstall", error),
        },
        SandboxAction::Sync => match admin.sync_tool_roots().await {
            Ok(sync) => {
                let summary = tool_root_changes(&sync)
                    .unwrap_or_else(|| "Sandbox tool roots are up to date.".to_owned());
                (None, summary)
            }
            Err(error) => failure("Sandbox tool-root sync", error),
        },
        SandboxAction::Suggest { add } => {
            let suggestions = match admin.suggest_tool_roots().await {
                Ok(suggestions) => suggestions,
                Err(error) => return failure("Sandbox tool-root suggestion", error),
            };
            if suggestions.is_empty() {
                return (None, "No tool folders to suggest".to_owned());
            }
            let mut markdown = String::from("### Suggested tool roots\n\n");
            for suggestion in &suggestions {
                markdown.push_str(&format!(
                    "- `{}`: {}\n",
                    suggestion.root.replace('`', "'"),
                    suggestion.reason
                ));
            }
            if !add {
                markdown.push_str(&format!(
                    "\nRun `{COMMAND} suggest add` to add them all to `toolRoots`, or add the ones you want to `{}` and run `{COMMAND} sync`.\n",
                    admin.settings_file().display()
                ));
                return (
                    Some(markdown),
                    format!("{} tool folder(s) suggested", suggestions.len()),
                );
            }
            let roots = suggestions
                .into_iter()
                .map(|suggestion| suggestion.root)
                .collect::<Vec<_>>();
            let added = match admin.add_tool_roots(&roots) {
                Ok(added) => added,
                Err(error) => return failure("Adding tool roots", error),
            };
            markdown.push_str(&format!(
                "\nAdded {} tool root(s) to `{}`.\n",
                added.len(),
                admin.settings_file().display()
            ));
            let synced = match SandboxAdmin::from_environment() {
                Ok(admin) => admin.sync_tool_roots().await,
                Err(error) => Err(error),
            };
            match synced {
                Ok(sync) => {
                    if let Some(changes) = tool_root_changes(&sync) {
                        markdown.push_str(&format!("{changes}\n"));
                    }
                    (Some(markdown), "Tool roots added".to_owned())
                }
                Err(error) => {
                    markdown.push_str(&format!(
                        "\nThe grants failed: {error:#}. Run `{COMMAND} sync` to try again.\n"
                    ));
                    (
                        Some(markdown),
                        "Tool roots added; the grants failed".to_owned(),
                    )
                }
            }
        }
        SandboxAction::Trust => {
            match admin.trust_git_folder(workspace.as_deref().expect("trust workspace")) {
                Ok(root) => {
                    let mut markdown = format!(
                        "Sandboxed git now trusts `{}`. It may run that repository's hooks and configuration inside the sandbox. New tabs (`/new`) pick it up.",
                        root.display()
                    );
                    if !cfg!(windows) {
                        markdown.push_str(" Folder trust matters on Windows only: elsewhere sandboxed commands keep your user id, so git needs none.");
                    }
                    (
                        Some(markdown),
                        "Repository trusted for sandboxed git".to_owned(),
                    )
                }
                Err(error) => failure("Trusting the repository", error),
            }
        }
    }
}

pub(crate) fn is_jsonl_export_path(output_path: &str) -> bool {
    output_path.to_ascii_lowercase().ends_with(".jsonl")
}

pub(crate) enum SessionExportSource {
    Local(SessionReadHandle),
    Remote {
        client: RemoteServerClient,
        id: SessionId,
    },
}

pub(crate) fn handle_tui_export_command(
    app: &mut App,
    tab_id: usize,
    source: Option<SessionExportSource>,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    prompt: &str,
) -> bool {
    let trimmed = prompt.trim();
    let Some(argument) = trimmed.strip_prefix("/export") else {
        return false;
    };
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return false;
    }
    let output_path = argument.trim();
    let Some(source) = source else {
        app.status = "Session export is unavailable for this tab".to_owned();
        clear_submitted_command(app, prompt);
        return true;
    };
    // The exporter reads the session and writes the file, so both run off the event
    // loop and the status line reports what the reply carries.
    let output_path = (!output_path.is_empty()).then(|| output_path.to_owned());
    let event_tx = event_tx.clone();
    app.status = "Exporting session…".to_owned();
    clear_submitted_command(app, prompt);
    let format = if output_path.as_deref().is_some_and(is_jsonl_export_path) {
        vanora_core::SessionExportFormat::Jsonl
    } else {
        vanora_core::SessionExportFormat::Html
    };
    tokio::spawn(async move {
        use vanora_core::SessionExportFormat;
        let result = match source {
            SessionExportSource::Local(reader) => {
                tokio::task::spawn_blocking(move || match format {
                    SessionExportFormat::Html => reader.export_html(output_path.as_deref()),
                    SessionExportFormat::Jsonl => reader.export_jsonl(output_path.as_deref()),
                })
                .await
                .map_err(anyhow::Error::from)
                .and_then(std::convert::identity)
            }
            SessionExportSource::Remote { client, id } => {
                export_remote_session(client, id, output_path, format).await
            }
        }
        .map_err(|error| format!("{error:#}"));
        let _ = event_tx.send((tab_id, UiEvent::ExportFinished { format, result }));
    });
    true
}

pub(crate) async fn export_remote_session(
    client: RemoteServerClient,
    id: SessionId,
    output_path: Option<String>,
    format: vanora_core::SessionExportFormat,
) -> Result<PathBuf> {
    use tokio::io::AsyncWriteExt as _;
    use vanora_core::{SessionExportFormat, check_export_destination, resolve_session_export_path};

    let (destination, file) = tokio::task::spawn_blocking(move || {
        let cwd = std::env::current_dir().context("find local export directory")?;
        let destination =
            resolve_session_export_path(&cwd, id, output_path.as_deref().map(Path::new), format)?;
        if let Ok(config_dir) = user_config_dir() {
            let store = VanoraSettings::read_for_workspace(&cwd, &config_dir).session_store()?;
            check_export_destination(
                &destination,
                &store,
                &format.extension().to_ascii_uppercase(),
            )?;
        }
        let parent = destination
            .parent()
            .context("export destination has no parent")?;
        let file =
            tempfile::NamedTempFile::new_in(parent).context("create temporary export file")?;
        Ok::<_, anyhow::Error>((destination, file))
    })
    .await??;
    let (file, temporary_path) = file.into_parts();
    let mut file = tokio::fs::File::from_std(file);
    let session_id = id.to_string();
    match format {
        SessionExportFormat::Html => client.download_session_html(&session_id, &mut file).await?,
        SessionExportFormat::Jsonl => {
            client
                .download_session_jsonl(&session_id, &mut file)
                .await?
        }
    }
    file.flush().await.context("flush session export")?;
    drop(file);
    tokio::task::spawn_blocking(move || {
        temporary_path
            .persist(&destination)
            .context("save session export")?;
        Ok(destination)
    })
    .await?
}

pub(crate) fn handle_tui_theme_command(app: &mut App, prompt: &str) -> bool {
    let Some(parsed) = parse_tui_theme_command(prompt) else {
        return false;
    };
    match parsed {
        Err(message) => {
            app.status = message;
            clear_submitted_command(app, prompt);
        }
        Ok(ThemeCommand::Show) => {
            app.status = format!(
                "Theme: {} · active palette: {}",
                theme::active_setting(),
                theme::active_name()
            );
            clear_submitted_command(app, prompt);
        }
        Ok(ThemeCommand::Open) => {
            let items = theme::available_settings();
            let current_setting = theme::active_setting();
            let current_name = theme::active_name();
            let selected = items
                .iter()
                .position(|item| item == &current_setting)
                .or_else(|| items.iter().position(|item| item == &current_name))
                .unwrap_or(0);
            app.theme_picker = Some(ThemePicker::new(items, selected));
            app.scroll_from_bottom = 0;
            app.status = "Choose a theme".to_owned();
            clear_submitted_command(app, prompt);
        }
        Ok(ThemeCommand::Reload) => match theme::reload_custom_themes() {
            Ok(reload) => {
                let warnings = if reload.warnings.is_empty() {
                    String::new()
                } else {
                    format!(
                        " · {} warning(s): {}",
                        reload.warnings.len(),
                        reload.warnings.join("; ")
                    )
                };
                app.status = if reload.fell_back_to_system {
                    format!(
                        "Reloaded {} custom theme(s) · selected theme unavailable; switched to system and saved preference{warnings}",
                        reload.loaded
                    )
                } else {
                    format!("Reloaded {} custom theme(s){warnings}", reload.loaded)
                };
                clear_submitted_command(app, prompt);
            }
            Err(error) => {
                app.status = format!(
                    "Could not reload themes: {}",
                    sanitize_terminal_text(&format!("{error:#}"))
                );
            }
        },
        Ok(ThemeCommand::Set(setting)) => match theme::save_setting(&setting) {
            Ok(name) => {
                app.status = format!("Theme set to {name}");
                clear_submitted_command(app, prompt);
            }
            Err(error) => {
                app.status = format!(
                    "Could not set theme: {}",
                    sanitize_terminal_text(&format!("{error:#}"))
                );
            }
        },
    }
    true
}

pub(crate) fn available_settings_rows(app: &App) -> Vec<SettingsRow> {
    if app.is_view_only() {
        return vec![SettingsRow::Theme];
    }
    let mut rows = vec![
        SettingsRow::Model,
        SettingsRow::ThinkingLevel,
        SettingsRow::Theme,
        SettingsRow::TuiMode,
        SettingsRow::FullscreenExitOutput,
        SettingsRow::DefaultProjectTrust,
        SettingsRow::AutoCompaction,
        SettingsRow::CompactionThreshold,
        SettingsRow::AutoRetry,
        SettingsRow::TaskCompletionNotifications,
        SettingsRow::SteeringMode,
        SettingsRow::FollowUpMode,
        SettingsRow::Transport,
        SettingsRow::HttpIdleTimeout,
        SettingsRow::EditorPadding,
        SettingsRow::OutputPadding,
        SettingsRow::AutocompleteMaxVisible,
        SettingsRow::ClearOnShrink,
        SettingsRow::HideThinking,
        SettingsRow::NoticeCacheMisses,
        SettingsRow::NoticeCacheWarming,
        SettingsRow::NoticeCompactionCosts,
        SettingsRow::NoticeReasoningDrops,
        SettingsRow::ShowTips,
        SettingsRow::QuietStartup,
        SettingsRow::InstallTelemetry,
        SettingsRow::DoubleEscape,
        SettingsRow::TreeFilter,
        SettingsRow::Warnings,
        SettingsRow::SkillCommands,
        SettingsRow::ShowImages,
        SettingsRow::ImageWidth,
        SettingsRow::AutoResizeImages,
        SettingsRow::BlockImages,
        SettingsRow::HardwareCursor,
        SettingsRow::TerminalProgress,
        SettingsRow::Scrollbar,
        SettingsRow::CopyBehavior,
        SettingsRow::WheelScroll,
        SettingsRow::Mermaid,
        SettingsRow::ModelThinking,
        SettingsRow::CodeIndent,
    ];
    if app.remote_access.is_some() {
        rows.retain(|row| *row != SettingsRow::CompactionThreshold);
    }
    rows
}

/// Pi's transport choices, in picker order.
const TRANSPORT_CHOICES: [PreferredTransport; 4] = [
    PreferredTransport::Sse,
    PreferredTransport::Websocket,
    PreferredTransport::WebsocketCached,
    PreferredTransport::Auto,
];

/// The next transport choice after `transport`.
pub(crate) fn next_transport(transport: PreferredTransport) -> PreferredTransport {
    match TRANSPORT_CHOICES
        .iter()
        .position(|choice| *choice == transport)
    {
        Some(index) => TRANSPORT_CHOICES[(index + 1) % TRANSPORT_CHOICES.len()],
        None => TRANSPORT_CHOICES[0],
    }
}

/// How a boolean setting prints, the spelling the settings files and pi both use.
pub(crate) fn bool_value(value: bool) -> &'static str {
    if value { "true" } else { "false" }
}

/// How the copy behavior prints: a selection copied when it settles, or only when asked for.
pub(crate) fn copy_behavior_value(copy_on_select: bool) -> &'static str {
    if copy_on_select {
        "on select"
    } else {
        "explicit"
    }
}

/// The `Default thinking level per model` value: how many models carry an override.
pub(crate) fn model_thinking_overrides_summary(
    overrides: &BTreeMap<String, ThinkingSelection>,
) -> String {
    match overrides.len() {
        0 => "none".to_owned(),
        1 => "1 model".to_owned(),
        count => format!("{count} models"),
    }
}

pub(crate) fn app_tui_preferences(app: &App) -> preferences::TuiPreferences {
    let current = preferences::current();
    preferences::TuiPreferences {
        editor_padding_x: app.editor_padding_x,
        output_pad: app.output_pad,
        autocomplete_max_visible: app.autocomplete_max_visible,
        clear_on_shrink: current.clear_on_shrink,
        task_completion_notification_mode: app.task_completion_notification_mode,
        hide_thinking_block: !app.show_thinking_blocks,
        notice_cache_misses: app.notice_cache_misses,
        notice_cache_warming: app.notice_cache_warming,
        notice_compaction_costs: app.notice_compaction_costs,
        notice_reasoning_drops: app.notice_reasoning_drops,
        show_tips: app.show_tips,
        quiet_startup: app.quiet_startup,
        double_escape_action: app.double_escape_action,
        tree_filter_mode: app.tree_filter_mode,
        enable_skill_commands: app.enable_skill_commands,
        show_images: app.show_images,
        image_width_cells: app.image_width_cells,
        auto_resize_images: app.auto_resize_images,
        block_images: app.block_images,
        show_hardware_cursor: app.show_hardware_cursor,
        show_terminal_progress: app.show_terminal_progress,
        fullscreen_scrollbar: app.scrollbar_mode,
        fullscreen_copy_on_select: app.copy_on_select,
        fullscreen_wheel_scroll_lines: app.wheel_scroll_lines,
        tui_mode: current.tui_mode,
        fullscreen_exit_output: current.fullscreen_exit_output,
        default_project_trust: current.default_project_trust,
        markdown_mermaid: current.markdown_mermaid,
        markdown_code_block_indent: current.markdown_code_block_indent,
    }
}

pub(crate) fn settings_row_value(app: &App, row: SettingsRow) -> String {
    match row {
        SettingsRow::Model => app
            .current_model_value
            .as_deref()
            .map_or_else(|| app.model_label.clone(), model_value_label),
        SettingsRow::ThinkingLevel => thinking_selection_label(app.thinking_selection).to_owned(),
        SettingsRow::Theme => theme::active_setting(),
        SettingsRow::AutoCompaction => bool_value(app.auto_compaction_enabled).to_owned(),
        SettingsRow::CompactionThreshold => match &app.compaction_threshold_draft {
            Some(draft) => format!("‹ {} ›", compaction_threshold_value(draft.percent)),
            None => compaction_threshold_value(app.compaction_trigger_percent),
        },
        SettingsRow::AutoRetry => bool_value(app.auto_retry_enabled).to_owned(),
        SettingsRow::TaskCompletionNotifications => {
            app.task_completion_notification_mode.as_str().to_owned()
        }
        SettingsRow::SteeringMode => queue_mode_label(app.steering_mode).to_owned(),
        SettingsRow::FollowUpMode => queue_mode_label(app.follow_up_mode).to_owned(),
        SettingsRow::Transport => app.preferred_transport.as_str().to_owned(),
        SettingsRow::HttpIdleTimeout => {
            vanora_core::format_http_idle_timeout(app.http_idle_timeout_ms)
        }
        SettingsRow::EditorPadding => app.editor_padding_x.to_string(),
        SettingsRow::OutputPadding => app.output_pad.to_string(),
        SettingsRow::AutocompleteMaxVisible => app.autocomplete_max_visible.to_string(),
        SettingsRow::ClearOnShrink => bool_value(preferences::current().clear_on_shrink).to_owned(),
        SettingsRow::HideThinking => bool_value(!app.show_thinking_blocks).to_owned(),
        SettingsRow::NoticeCacheMisses => bool_value(app.notice_cache_misses).to_owned(),
        SettingsRow::NoticeCacheWarming => bool_value(app.notice_cache_warming).to_owned(),
        SettingsRow::NoticeCompactionCosts => bool_value(app.notice_compaction_costs).to_owned(),
        SettingsRow::NoticeReasoningDrops => bool_value(app.notice_reasoning_drops).to_owned(),
        SettingsRow::ShowTips => bool_value(app.show_tips).to_owned(),
        SettingsRow::QuietStartup => bool_value(app.quiet_startup).to_owned(),
        SettingsRow::InstallTelemetry => bool_value(app.install_telemetry).to_owned(),
        SettingsRow::DoubleEscape => app.double_escape_action.as_str().to_owned(),
        SettingsRow::TreeFilter => app.tree_filter_mode.label().to_owned(),
        SettingsRow::Warnings => {
            if app.anthropic_extra_usage_warning {
                "1 enabled".to_owned()
            } else {
                "off".to_owned()
            }
        }
        SettingsRow::SkillCommands => bool_value(app.enable_skill_commands).to_owned(),
        SettingsRow::ShowImages => bool_value(app.show_images).to_owned(),
        SettingsRow::ImageWidth => app.image_width_cells.to_string(),
        SettingsRow::AutoResizeImages => {
            if app.remote_access.is_some() && !app.remote_image_auto_resize_known {
                "Unavailable".to_owned()
            } else {
                bool_value(app.auto_resize_images).to_owned()
            }
        }
        SettingsRow::BlockImages => bool_value(app.block_images).to_owned(),
        SettingsRow::HardwareCursor => bool_value(app.show_hardware_cursor).to_owned(),
        SettingsRow::TerminalProgress => bool_value(app.show_terminal_progress).to_owned(),
        SettingsRow::Scrollbar => app.scrollbar_mode.as_str().to_owned(),
        SettingsRow::CopyBehavior => copy_behavior_value(app.copy_on_select).to_owned(),
        SettingsRow::WheelScroll => match app.wheel_scroll_lines {
            Some(lines) => lines.to_string(),
            None => "auto".to_owned(),
        },
        SettingsRow::TuiMode => preferences::current().tui_mode.as_str().to_owned(),
        SettingsRow::FullscreenExitOutput => preferences::current()
            .fullscreen_exit_output
            .as_str()
            .to_owned(),
        SettingsRow::DefaultProjectTrust => preferences::current()
            .default_project_trust
            .as_str()
            .to_owned(),
        SettingsRow::Mermaid => preferences::current().markdown_mermaid.as_str().to_owned(),
        SettingsRow::ModelThinking => model_thinking_overrides_summary(&app.model_thinking_levels),
        SettingsRow::CodeIndent => {
            format!("{:?}", preferences::markdown_code_block_indent())
        }
    }
}

pub(crate) fn open_settings_picker(app: &mut App) {
    let items = available_settings_rows(app);
    app.settings_picker = Some(SettingsPicker { items, selected: 0 });
    app.compaction_threshold_draft = None;
    app.cancel_prompt_autocomplete();
    app.scroll_from_bottom = 0;
    app.status = "Settings".to_owned();
}

pub(crate) fn compaction_threshold_value(percent: Option<u8>) -> String {
    percent.map_or_else(|| "Default".to_owned(), |percent| format!("{percent}%"))
}

/// Open the `Warnings` submenu against the user settings file.
pub(crate) fn open_warnings_picker(app: &mut App) {
    open_warnings_picker_at(app, theme::settings_path());
}

/// Open the `Warnings` submenu against an explicit settings file.
pub(crate) fn open_warnings_picker_at(app: &mut App, settings_path: PathBuf) {
    app.warnings_picker = Some(WarningsPicker {
        settings_path,
        selected: 0,
    });
    app.cancel_prompt_autocomplete();
    app.scroll_from_bottom = 0;
    app.status = "Warnings".to_owned();
}

/// Open the per-model thinking picker against the user settings file.
pub(crate) fn open_model_thinking_picker(app: &mut App) {
    open_model_thinking_picker_at(app, theme::settings_path());
}

/// Open the per-model thinking picker against an explicit settings file.
pub(crate) fn open_model_thinking_picker_at(app: &mut App, settings_path: PathBuf) {
    let (overrides, read_error) = match vanora_core::read_model_thinking_levels_at(&settings_path) {
        Ok(overrides) => (overrides, None),
        Err(error) => (
            BTreeMap::new(),
            Some(format!(
                "Could not read model thinking overrides: {}",
                sanitize_terminal_text(&format!("{error:#}"))
            )),
        ),
    };
    let models = app.model_autocomplete_items.clone();
    let selected = app
        .current_model_value
        .as_deref()
        .and_then(|current| models.iter().position(|model| model.value == current))
        .unwrap_or(0);
    app.model_thinking_levels = overrides.clone();
    app.model_thinking_picker = Some(ModelThinkingPicker {
        settings_path,
        models,
        overrides,
        stage: ModelThinkingStage::Models,
        selected,
    });
    app.cancel_prompt_autocomplete();
    app.scroll_from_bottom = 0;
    app.status = read_error.unwrap_or_else(|| "Default thinking level per model".to_owned());
}

pub(crate) fn handle_tui_settings_command(app: &mut App, prompt: &str) -> bool {
    let trimmed = prompt.trim();
    let Some(argument) = trimmed.strip_prefix("/settings") else {
        return false;
    };
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return false;
    }
    if !argument.trim().is_empty() {
        app.status = "Use /settings without arguments".to_owned();
    } else {
        open_settings_picker(app);
    }
    clear_submitted_command(app, prompt);
    true
}

pub(crate) fn scoped_model_key(provider: &str, model_id: &str) -> String {
    format!("{provider}/{model_id}")
}

pub(crate) fn scoped_selection_is_enabled(enabled: Option<&[String]>, key: &str) -> bool {
    enabled.is_none_or(|ids| ids.iter().any(|id| id == key))
}

pub(crate) fn scoped_selection_toggle(
    enabled: Option<&[String]>,
    all_ids: &[String],
    key: &str,
) -> Option<Vec<String>> {
    let ids = match enabled {
        None => all_ids
            .iter()
            .filter(|id| id.as_str() != key)
            .cloned()
            .collect::<Vec<_>>(),
        Some(ids) => {
            let mut ids = ids.to_vec();
            if let Some(index) = ids.iter().position(|id| id == key) {
                ids.remove(index);
            } else {
                ids.push(key.to_owned());
            }
            ids
        }
    };
    if ids.len() == all_ids.len() && all_ids.iter().all(|id| ids.contains(id)) {
        None
    } else {
        Some(ids)
    }
}

pub(crate) fn scoped_selection_from_scope(
    scope: &[ScopedModel],
    options: &[ScopedModelOption],
) -> Option<Vec<String>> {
    if scope.is_empty() {
        return None;
    }
    let all_ids = options
        .iter()
        .map(ScopedModelOption::key)
        .collect::<Vec<_>>();
    let enabled = scope
        .iter()
        .map(|model| scoped_model_key(&model.provider, &model.model_id))
        .filter(|key| all_ids.iter().any(|id| id == key))
        .collect::<Vec<_>>();
    if enabled == all_ids && scope.iter().all(|model| model.thinking_level.is_none()) {
        None
    } else {
        Some(enabled)
    }
}

/// The picks in the editor's row order.
///
/// The rows are the order the save and the session cycle use, so every editor edit rebuilds its
/// selection through here instead of appending to the order the picks were made in. An implicit
/// "every model" selection becomes the explicit row list, so a reorder of all models still has an
/// order to apply.
pub(crate) fn scoped_selection_in_row_order(
    enabled: Option<&[String]>,
    row_ids: &[String],
) -> Vec<String> {
    let Some(ids) = enabled else {
        return row_ids.to_vec();
    };
    row_ids
        .iter()
        .filter(|id| ids.iter().any(|picked| picked == *id))
        .cloned()
        .collect()
}

/// [`scoped_selection_toggle`] followed by the row-order rebuild the editor keeps.
pub(crate) fn scoped_editor_toggle(
    enabled: Option<&[String]>,
    row_ids: &[String],
    key: &str,
) -> Option<Vec<String>> {
    scoped_selection_toggle(enabled, row_ids, key)
        .map(|ids| scoped_selection_in_row_order(Some(&ids), row_ids))
}

/// The selection after toggling one provider, and whether that provider ended up enabled.
pub(crate) struct ScopedProviderToggle {
    pub(crate) enabled_ids: Option<Vec<String>>,
    pub(crate) enabled: bool,
}

/// Toggle every model of one provider: all of them on when any is off, all off when all are on.
pub(crate) fn scoped_provider_toggle(
    enabled: Option<&[String]>,
    row_ids: &[String],
    provider_ids: &[String],
) -> ScopedProviderToggle {
    let provider_enabled = provider_ids
        .iter()
        .all(|id| scoped_selection_is_enabled(enabled, id));
    let mut ids = match enabled {
        None => row_ids.to_vec(),
        Some(ids) => ids.to_vec(),
    };
    if provider_enabled {
        ids.retain(|id| !provider_ids.contains(id));
    } else {
        for id in provider_ids {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
    }
    let ordered = scoped_selection_in_row_order(Some(&ids), row_ids);
    ScopedProviderToggle {
        enabled_ids: (ordered.len() != row_ids.len()).then_some(ordered),
        enabled: !provider_enabled,
    }
}

/// The scope for a selection in the order [`scoped_selection_in_row_order`] produced.
///
/// Unlike the plain selection rules this keeps a complete list: a reordered "all models" scope
/// still reaches the session so `/model` cycles in the new order instead of provider order.
pub(crate) fn scoped_scope_from_selection(
    enabled: Option<&[String]>,
    options: &[ScopedModelOption],
    pins: &[ScopedModel],
) -> Vec<ScopedModel> {
    let Some(ids) = enabled else {
        return Vec::new();
    };
    ids.iter()
        .filter_map(|id| {
            options.iter().find_map(|option| {
                (option.key() == *id).then(|| ScopedModel {
                    provider: option.provider.clone(),
                    model_id: option.model_id.clone(),
                    thinking_level: pins.iter().find_map(|model| {
                        (model.provider == option.provider && model.model_id == option.model_id)
                            .then_some(model.thinking_level)
                            .flatten()
                    }),
                })
            })
        })
        .collect()
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum ScopedModelsSave {
    Clear,
    Persist(Vec<ScopedModel>),
}

pub(crate) fn scoped_models_save_action(
    enabled: Option<&[String]>,
    options: &[ScopedModelOption],
    pins: &[ScopedModel],
) -> ScopedModelsSave {
    let scope = scoped_scope_from_selection(enabled, options, pins);
    if scoped_selection_from_scope(&scope, options).is_none() {
        ScopedModelsSave::Clear
    } else {
        ScopedModelsSave::Persist(scope)
    }
}

pub(crate) fn scoped_selection_label(enabled: Option<&[String]>, total: usize) -> String {
    match enabled {
        None => format!("all {total} enabled"),
        Some(ids) => format!("{}/{} enabled", ids.len(), total),
    }
}

pub(crate) fn open_scoped_models_editor(app: &mut App) {
    if app.scoped_model_options.is_empty() {
        app.status = "No authenticated chat models are available for this session".to_owned();
        return;
    }
    let all_ids = app
        .scoped_model_options
        .iter()
        .map(ScopedModelOption::key)
        .collect::<Vec<_>>();
    let enabled_ids = scoped_selection_from_scope(&app.scoped_models, &app.scoped_model_options);
    app.scoped_model_pins = app.scoped_models.clone();
    let current_model = app.current_model_value.clone();
    let mut items = app
        .scoped_model_options
        .iter()
        .map(|option| ScopedModelsEditorItem {
            provider: option.provider.clone(),
            model_id: option.model_id.clone(),
            key: option.key(),
            name: option.name.clone(),
            current: current_model.as_deref() == Some(option.key().as_str()),
        })
        .collect::<Vec<_>>();
    // The session's scope order leads the rows, so a saved reorder is still on screen when the
    // editor reopens and the save writes back the order the user sees. The rest keep provider order.
    items.sort_by_key(|item| {
        app.scoped_models
            .iter()
            .position(|model| scoped_model_key(&model.provider, &model.model_id) == item.key)
            .unwrap_or(usize::MAX)
    });
    let selected = items
        .iter()
        .position(|item| item.current)
        .unwrap_or_default();
    let label = scoped_selection_label(enabled_ids.as_deref(), all_ids.len());
    app.scoped_models_editor = Some(ScopedModelsEditor {
        items,
        selected,
        enabled_ids,
        dirty: false,
    });
    app.scoped_models_query = LineEditor::default();
    app.cancel_prompt_autocomplete();
    app.scroll_from_bottom = 0;
    app.status = format!("Model scope · {label}");
}

pub(crate) fn parse_tui_scoped_models_command(
    prompt: &str,
) -> Option<std::result::Result<(), String>> {
    let trimmed = prompt.trim();
    let argument = trimmed.strip_prefix("/scoped-models")?;
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    if argument.trim().is_empty() {
        Some(Ok(()))
    } else {
        Some(Err("Use /scoped-models without arguments".to_owned()))
    }
}

pub(crate) fn handle_tui_scoped_models_command(
    app: &mut App,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    prompt: &str,
) -> bool {
    let Some(parsed) = parse_tui_scoped_models_command(prompt) else {
        return false;
    };
    match parsed {
        Ok(()) if app.is_view_only() => {
            app.status = "Model scope editing requires write access".to_owned();
        }
        Ok(()) if app.remote_access.is_some() => {
            app.status = if setting_tx
                .send(SessionSettingRequest::LoadScopedModels)
                .is_ok()
            {
                "Loading model scope from the connected Core…".to_owned()
            } else {
                "Model scope unavailable · session disconnected".to_owned()
            };
        }
        Ok(()) => open_scoped_models_editor(app),
        Err(message) => app.status = message,
    }
    clear_submitted_command(app, prompt);
    true
}

pub(crate) fn durable_task_status(task: &RemoteDurableTask) -> &str {
    task.state
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
}

pub(crate) fn durable_task_row(task: &RemoteDurableTask) -> String {
    let blocked = task
        .blocked_reason
        .as_deref()
        .filter(|reason| !reason.trim().is_empty())
        .map(|reason| format!(" · blocked: {}", sanitize_single_line(reason)))
        .unwrap_or_default();
    format!(
        "#{} · {} v{} · {} · restarts {}{blocked}",
        task.id,
        sanitize_single_line(&task.kind),
        task.version,
        sanitize_single_line(durable_task_status(task)),
        task.restarts
    )
}

pub(crate) fn durable_entry_row(entry: &RemoteDurableEntry) -> String {
    let by_task = entry
        .by_task_id
        .map(|task_id| format!(" · task #{task_id}"))
        .unwrap_or_default();
    let data = entry
        .data
        .as_ref()
        .map(|data| format!(" · {}", sanitize_single_line(&data.to_string())))
        .unwrap_or_default();
    format!(
        "#{} · {}{by_task}{data}",
        entry.id,
        sanitize_single_line(&entry.kind)
    )
}

pub(crate) fn durable_detail_begin_next_page(detail: &mut DurableTaskDetail) -> Option<i64> {
    if detail.loading {
        return None;
    }
    let after = detail.next_after?;
    detail.loading = true;
    Some(after)
}

pub(crate) fn durable_detail_append_page(
    detail: &mut DurableTaskDetail,
    page: RemoteDurableEntriesPage,
) {
    for entry in page.entries {
        if !detail
            .entries
            .iter()
            .any(|existing| existing.id == entry.id)
        {
            detail.entries.push(entry);
        }
    }
    detail.next_after = page.next_after;
    detail.loading = false;
}

pub(crate) fn request_durable_tasks(
    client: RemoteServerClient,
    tab_id: usize,
    event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    tokio::spawn(async move {
        let result = client
            .list_durable_tasks()
            .await
            .map_err(|error| format!("{error:#}"));
        let _ = event_tx.send((tab_id, UiEvent::DurableTasksLoaded { result }));
    });
}

pub(crate) fn request_durable_task_detail(
    client: RemoteServerClient,
    tab_id: usize,
    task_id: i64,
    event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    tokio::spawn(async move {
        let result = async {
            let task = client.get_durable_task(task_id).await?;
            let page = client
                .get_durable_conversation_entries_page(task.conversation_id, None, Some(50))
                .await?;
            Ok::<_, anyhow::Error>((task, page))
        }
        .await
        .map_err(|error| format!("{error:#}"));
        let _ = event_tx.send((tab_id, UiEvent::DurableTaskDetailLoaded { task_id, result }));
    });
}

pub(crate) fn request_durable_entries_page(
    client: RemoteServerClient,
    tab_id: usize,
    task_id: i64,
    conversation_id: i64,
    after: i64,
    event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    tokio::spawn(async move {
        let result = client
            .get_durable_conversation_entries_page(conversation_id, Some(after), Some(50))
            .await
            .map_err(|error| format!("{error:#}"));
        let _ = event_tx.send((
            tab_id,
            UiEvent::DurableEntriesPageLoaded { task_id, result },
        ));
    });
}

pub(crate) fn parse_tui_durable_command(prompt: &str) -> Option<std::result::Result<(), String>> {
    let trimmed = prompt.trim();
    let argument = trimmed.strip_prefix("/durable")?;
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    if argument.trim().is_empty() {
        Some(Ok(()))
    } else {
        Some(Err("Use /durable without arguments".to_owned()))
    }
}

pub(crate) fn handle_tui_durable_command(
    app: &mut App,
    tab_id: usize,
    remote: Option<(RemoteServerClient, RemoteAccess)>,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    prompt: &str,
) -> bool {
    let Some(parsed) = parse_tui_durable_command(prompt) else {
        return false;
    };
    match parsed {
        Err(message) => app.status = message,
        Ok(()) => match remote {
            Some((client, RemoteAccess::Owner)) => {
                app.durable_panel = Some(DurablePanel {
                    tasks: Vec::new(),
                    selected: 0,
                    loading: true,
                    detail: None,
                });
                app.scroll_from_bottom = 0;
                app.status = "Loading Durable tasks…".to_owned();
                request_durable_tasks(client, tab_id, event_tx.clone());
            }
            Some((_, RemoteAccess::Grant { .. } | RemoteAccess::Paired { .. })) => {
                app.status = "Durable tasks require the host owner".to_owned();
            }
            None => {
                app.status =
                    "Durable is owner/server-only · connect to a Vanora server as its owner"
                        .to_owned();
            }
        },
    }
    clear_submitted_command(app, prompt);
    true
}

/// The Durable panel rows: every section opens with the blank row its leading newline painted,
/// and the body ends on the empty row its trailing newline opened.
pub(crate) fn render_durable_panel(panel: &DurablePanel) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if let Some(detail) = &panel.detail {
        push_panel_section(&mut lines, "── Durable task detail ──");
        for (label, value) in durable_detail_fields(detail) {
            lines.push(plain_row(format!(
                "  {label}: {}",
                sanitize_terminal_text(&value)
            )));
        }
        push_panel_section(&mut lines, "── Durable transcript ──");
        if detail.entries.is_empty() {
            lines.push(muted_row(if detail.loading {
                "  Loading transcript…"
            } else {
                "  No transcript entries on this page."
            }));
        } else {
            for entry in &detail.entries {
                lines.push(plain_row(format!("  {}", durable_entry_row(entry))));
            }
        }
        if detail.loading && !detail.entries.is_empty() {
            lines.push(muted_row("  Loading next page…"));
        } else if detail.next_after.is_some() {
            lines.push(muted_row("  n load next transcript page"));
        } else {
            lines.push(muted_row("  End of transcript"));
        }
        lines.push(muted_row(
            "  Read-only · no submit, abort, or signal actions",
        ));
        lines.push(text::line(Vec::new()));
        return lines;
    }

    push_panel_section(&mut lines, "── Durable tasks ──");
    if panel.tasks.is_empty() {
        lines.push(muted_row(if panel.loading {
            "  Loading Durable tasks…"
        } else {
            "  No Durable tasks."
        }));
    } else {
        const VISIBLE_TASKS: usize = 10;
        let start = panel
            .selected
            .saturating_sub(VISIBLE_TASKS / 2)
            .min(panel.tasks.len().saturating_sub(VISIBLE_TASKS));
        for (index, task) in panel
            .tasks
            .iter()
            .enumerate()
            .skip(start)
            .take(VISIBLE_TASKS)
        {
            let marker = if index == panel.selected { "›" } else { " " };
            let row = format!("{marker} {}", durable_task_row(task));
            let token = if index == panel.selected {
                "text"
            } else {
                "muted"
            };
            lines.push(text::line(vec![text::span(theme::fg(token), row)]));
        }
        if panel.tasks.len() > VISIBLE_TASKS {
            lines.push(muted_row(format!(
                "  ({}/{})",
                panel.selected + 1,
                panel.tasks.len()
            )));
        }
    }
    if panel.loading && !panel.tasks.is_empty() {
        lines.push(muted_row("  Refreshing…"));
    }
    lines.push(muted_row(
        "  Read-only · no submit, abort, or signal actions",
    ));
    lines.push(text::line(Vec::new()));
    lines
}

/// Opens a panel section: the blank row the section's leading newline painted, then its header.
fn push_panel_section(lines: &mut Vec<Line<'static>>, title: &'static str) {
    lines.push(text::line(Vec::new()));
    lines.push(text::line(vec![text::span(theme::fg("accent"), title)]));
}

/// A panel body row in the theme's default colours.
pub(crate) fn plain_row(content: impl Into<String>) -> Line<'static> {
    text::line(vec![text::plain(content.into())])
}

/// A panel body row in the theme's muted foreground.
fn muted_row(content: impl Into<String>) -> Line<'static> {
    text::line(vec![text::span(theme::fg("muted"), content.into())])
}

pub(crate) fn durable_detail_fields(detail: &DurableTaskDetail) -> Vec<(&'static str, String)> {
    let task = &detail.task;
    let mut fields = vec![
        ("id", task.id.to_string()),
        ("conversation", task.conversation_id.to_string()),
        (
            "kind",
            format!("{} v{}", sanitize_single_line(&task.kind), task.version),
        ),
        ("status", durable_task_status(task).to_owned()),
        ("restarts", task.restarts.to_string()),
        ("background", task.background.to_string()),
        ("abort requested", task.abort_requested.to_string()),
    ];
    if let Some(request_id) = &task.request_id {
        fields.push(("request id", sanitize_single_line(request_id)));
    }
    if let Some(owner) = task.owner {
        fields.push(("owner", owner.to_string()));
    }
    if let Some(reason) = &task.blocked_reason {
        fields.push(("blocked", sanitize_single_line(reason)));
    }
    if let Some(reason) = &task.abort_reason {
        fields.push(("abort reason", sanitize_single_line(reason)));
    }
    if let Some(abandon) = task.abandon_on_restart {
        fields.push(("abandon on restart", abandon.to_string()));
    }
    if let Some(started) = task.started_at_ms {
        fields.push(("started at", format!("{started} ms")));
    }
    if let Some(ended) = task.ended_at_ms {
        fields.push(("ended at", format!("{ended} ms")));
    }
    fields.push(("input", sanitize_single_line(&task.input.to_string())));
    fields.push(("state", sanitize_single_line(&task.state.to_string())));
    if !task.memos.is_empty() {
        fields.push((
            "memos",
            sanitize_single_line(&serde_json::to_string(&task.memos).unwrap_or_default()),
        ));
    }
    fields
}

pub(crate) fn handle_tui_queue_mode_command(
    app: &mut App,
    queue: Option<&AgentQueueHandle>,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    mode: QueueInputMode,
    value: QueueMode,
) -> bool {
    if app.is_view_only() {
        app.status = format!(
            "View-only guest · {} mode changes are disabled",
            mode.label()
        );
        return true;
    }
    if let Some(queue) = queue {
        match mode {
            QueueInputMode::Steer => queue.set_steering_mode(value),
            QueueInputMode::FollowUp => queue.set_follow_up_mode(value),
        }
        let status = queue.status();
        app.steering_mode = status.steering_mode;
        app.follow_up_mode = status.follow_up_mode;
        app.queue_modes_initialized = true;
        app.status = format!(
            "{} mode: {} · queued messages use the updated boundary",
            mode.label(),
            queue_mode_label(value)
        );
        return true;
    }
    match setting_tx.send(SessionSettingRequest::QueueMode { mode, value }) {
        Ok(()) => {
            app.status = format!("{} mode: {}…", mode.label(), queue_mode_label(value));
        }
        Err(_) => {
            app.status = format!(
                "Session unavailable · {} mode change was not sent",
                mode.label()
            );
        }
    }
    true
}

#[cfg(test)]
pub(crate) fn discover_prompt_resources(
    tool_dir: &Path,
    agent_user_dir: &Path,
    settings_prompt_paths: &[PathBuf],
    settings_skill_paths: &[PathBuf],
) -> (Arc<PromptTemplates>, Arc<SkillCatalog>) {
    vanora_core::workspace_resources::discover_workspace_catalogs(
        tool_dir,
        agent_user_dir.parent(),
        true,
        true,
        settings_prompt_paths,
        settings_skill_paths,
    )
}

/// The resource groups the startup header lists. Each name list is sorted and deduplicated;
/// callers cap what one line shows.
#[cfg(test)]
pub(crate) fn startup_resources(
    tool_dir: &Path,
    templates: &PromptTemplates,
    skills: &SkillCatalog,
) -> Vec<(String, Vec<String>)> {
    startup_resources_with_trust(Some(tool_dir), templates, skills)
}

pub(crate) fn startup_resources_with_trust(
    project_dir: Option<&Path>,
    templates: &PromptTemplates,
    skills: &SkillCatalog,
) -> Vec<(String, Vec<String>)> {
    let context: Vec<String> = ["AGENTS.md", "CLAUDE.md"]
        .into_iter()
        .filter(|name| project_dir.is_some_and(|dir| dir.join(name).is_file()))
        .map(str::to_owned)
        .collect();
    let skill_names: Vec<String> = skills.iter().map(|skill| skill.name.clone()).collect();
    let prompt_names: Vec<String> = templates
        .commands()
        .map(|command| command.name.clone())
        .collect();
    [
        ("Context".to_owned(), context),
        ("Skills".to_owned(), skill_names),
        ("Prompts".to_owned(), prompt_names),
        ("Themes".to_owned(), theme::available_settings()),
    ]
    .into_iter()
    .map(|(label, mut names)| {
        names.sort();
        names.dedup();
        (label, names)
    })
    .collect()
}

pub(crate) fn reload_block_reason(app: &App) -> Option<&'static str> {
    if app.manual_compaction_pending {
        Some("Reload is unavailable while compaction is active")
    } else if matches!(
        app.state,
        RunState::Running
            | RunState::AwaitingInteraction
            | RunState::Cancelling
            | RunState::Uncertain
            | RunState::Connecting
    ) {
        Some("Reload is unavailable while a run is active")
    } else if app.bash_running {
        Some("Reload is unavailable while a bash command is running")
    } else if app.reload_status_pending.is_some() {
        Some("Workspace resources are already reloading")
    } else if app.has_pending_session_operation() {
        Some("Reload is unavailable while a session operation is pending")
    } else {
        None
    }
}

pub(crate) fn reload_warning_summary(warnings: &[String]) -> String {
    if warnings.is_empty() {
        String::new()
    } else {
        format!(" · {} warning(s): {}", warnings.len(), warnings.join("; "))
    }
}

pub(crate) fn handle_tui_reload_command(
    tab: &mut Tab,
    mode: &mut SessionMode,
    prompt: &str,
) -> bool {
    let trimmed = prompt.trim();
    let Some(argument) = trimmed.strip_prefix("/reload") else {
        return false;
    };
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return false;
    }
    if !argument.trim().is_empty() {
        tab.app.status = "Use /reload without arguments".to_owned();
        clear_submitted_command(&mut tab.app, prompt);
        return true;
    }
    // Refuse before touching any resource so a busy session never observes a
    // partial reload (for example keybindings without their matching theme).
    if let Some(reason) = reload_block_reason(&tab.app) {
        tab.app.status = reason.to_owned();
        clear_submitted_command(&mut tab.app, prompt);
        return true;
    }
    let reloaded_keymap = tab.app.keymap.reload();
    let mut warnings = reloaded_keymap.diagnostics().to_vec();
    let keymap_summary = if reloaded_keymap.diagnostics().is_empty() {
        "keybindings reloaded".to_owned()
    } else {
        format!(
            "keybindings reloaded with {} warning(s)",
            reloaded_keymap.diagnostics().len()
        )
    };
    let theme_summary = match theme::reload_custom_themes() {
        Ok(reload) => {
            warnings.extend(reload.warnings);
            if reload.fell_back_to_system {
                format!("{} custom theme(s) · using system theme", reload.loaded)
            } else {
                format!("{} custom theme(s) reloaded", reload.loaded)
            }
        }
        Err(error) => format!(
            "Theme reload failed · {}",
            sanitize_terminal_text(&format!("{error:#}"))
        ),
    };
    let frontend_summary = format!(
        "{theme_summary} · {keymap_summary}{}",
        reload_warning_summary(&warnings)
    );
    let app = &mut tab.app;
    let (request, summary) = match mode {
        SessionMode::Local(local) => {
            let Some(resources) = tab.local_resources.as_mut() else {
                app.status = "Project resources are unavailable for this tab".to_owned();
                clear_submitted_command(app, prompt);
                return true;
            };
            let (templates, skills) =
                vanora_core::workspace_resources::discover_workspace_catalogs_with_trust(
                    resources
                        .workspace_trusted
                        .then_some(resources.directory.as_path()),
                    resources.agent_user_dir.parent(),
                    true,
                    true,
                    &resources.prompt_paths,
                    &resources.skill_paths,
                );
            let template_count = templates.commands().count();
            let skill_count = skills.iter().count();
            resources.templates = Arc::clone(&templates);
            resources.skills = Arc::clone(&skills);
            app.prompt_resource_items = resources.autocomplete_items(app.enable_skill_commands);
            let autocomplete_count = app.prompt_resource_items.len();
            if resources.directory == local.settings.tool_dir
                && resources.workspace_trusted == local.settings.workspace_trusted
            {
                local.settings.prompt_templates = Arc::clone(&templates);
                local.settings.skills = Arc::clone(&skills);
            }
            app.startup_resources = startup_resources_with_trust(
                resources
                    .workspace_trusted
                    .then_some(resources.directory.as_path()),
                &templates,
                &skills,
            );
            (
                SessionSettingRequest::ReloadResources { templates, skills },
                format!(
                    "Reloaded {template_count} prompt template(s) · {skill_count} skill(s) · {autocomplete_count} autocomplete command(s) · {frontend_summary}"
                ),
            )
        }
        SessionMode::Remote(_) => (
            SessionSettingRequest::ReloadWorkspaceResources,
            frontend_summary,
        ),
    };
    if tab.setting_tx.send(request).is_ok() {
        app.status = format!("Refreshing workspace resources… · {summary}");
        app.reload_status_pending = Some(summary);
    } else {
        app.status = format!("Session unavailable · {summary}");
    }
    clear_submitted_command(app, prompt);
    true
}

pub(crate) fn parse_tui_session_name_command(prompt: &str) -> Option<SessionNameRequest> {
    let command = prompt.trim();
    let (name, end) = crate::slash_commands::slash_input(command)?;
    if name != "rename" {
        return None;
    }
    let (name, normalized) = normalize_session_name(command[end..].trim());
    Some(SessionNameRequest {
        command: command.to_owned(),
        name: (!name.is_empty()).then_some(name),
        normalized,
    })
}

pub(crate) fn prepare_init_prompt(tab: &mut Tab) -> Option<&'static str> {
    if let Some(resources) = &tab.local_resources {
        match std::fs::symlink_metadata(resources.directory.join("AGENTS.md")) {
            Ok(_) => {
                tab.app.status = "AGENTS.md already exists in the working directory".to_owned();
                return None;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tab.app.status = format!("Could not check for AGENTS.md: {error}");
                return None;
            }
        }
    }
    Some(
        "Create AGENTS.md in the current working directory with concise, repository-specific guidance for coding agents. Check whether AGENTS.md already exists before doing anything else. If it exists, leave it unchanged and report that it is already initialized.\n\n\
        Inspect the repository's README, project configuration, and source layout. Include the main directories, verified commands for building, testing, and linting, and conventions that contributors need to follow. Include only guidance supported by the repository. Write AGENTS.md as Markdown and leave other files unchanged.",
    )
}

pub(crate) fn open_session_rename(app: &mut App) {
    let name = app.session_name.as_deref().unwrap_or_default();
    let (name, _) = normalize_session_name(name);
    app.set_prompt(format!("/rename {name}"));
    app.rename_prefill = true;
    app.status = "Rename session · Enter save · Esc cancel".to_owned();
}

fn normalize_session_name(name: &str) -> (String, bool) {
    let mut normalized = String::with_capacity(name.len());
    let mut in_newline_run = false;
    for character in name.chars() {
        if matches!(character, '\r' | '\n') {
            if !in_newline_run {
                normalized.push(' ');
                in_newline_run = true;
            }
        } else {
            normalized.push(character);
            in_newline_run = false;
        }
    }
    let normalized = normalized.trim().to_owned();
    let changed = normalized != name;
    (normalized, changed)
}

pub(crate) fn handle_tui_session_info_command(
    app: &mut App,
    tab_id: usize,
    reader: Option<SessionReadHandle>,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    prompt: &str,
) -> bool {
    if prompt.trim() != "/session" {
        return false;
    }
    // The page opens at once, showing what it last read until the fresh read arrives.
    app.open_session_page();
    if app.session_info_pending {
        clear_submitted_command(app, prompt);
        return true;
    }

    let request = SessionInfoRequest {
        session_name: app.session_name.clone(),
    };
    if let Some(reader) = reader {
        let event_tx = event_tx.clone();
        let session_file = reader.session_file();
        app.session_info_pending = true;
        clear_submitted_command(app, prompt);
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || reader.load_flat()).await;
            let event = match result {
                Ok(Ok(snapshot)) => UiEvent::SessionInfoFinished {
                    session_name: snapshot.session_name,
                    session_file,
                    stats: Some(snapshot.stats),
                    error: None,
                    uncertain: false,
                },
                Ok(Err(error)) => UiEvent::SessionInfoFinished {
                    session_name: None,
                    session_file,
                    stats: None,
                    error: Some(format!("{error:#}")),
                    uncertain: false,
                },
                Err(error) => UiEvent::SessionInfoFinished {
                    session_name: None,
                    session_file,
                    stats: None,
                    error: Some(format!("session reader task failed: {error}")),
                    uncertain: false,
                },
            };
            let _ = event_tx.send((tab_id, event));
        });
    } else {
        match setting_tx.send(SessionSettingRequest::SessionInfo(request)) {
            Ok(()) => {
                app.session_info_pending = true;
                clear_submitted_command(app, prompt);
            }
            Err(_) => {
                app.finish_session_page(
                    None,
                    None,
                    None,
                    Some("the session is unavailable, so the request was not sent".to_owned()),
                );
            }
        }
    }
    true
}

/// A local session's own handle on its name, with what reports a change made through it the way
/// the session's worker reports one.
pub(crate) struct LiveSessionName<'a> {
    pub(crate) control: &'a vanora_core::SessionNameHandle,
    pub(crate) tab_id: usize,
    pub(crate) event_tx: &'a mpsc::UnboundedSender<(usize, UiEvent)>,
}

pub(crate) fn handle_tui_session_name_command(
    app: &mut App,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    live: Option<LiveSessionName<'_>>,
    prompt: &str,
) -> bool {
    let Some(request) = parse_tui_session_name_command(prompt) else {
        return false;
    };
    if app.is_view_only() {
        app.status = "View-only guest · session name changes are disabled".to_owned();
        return true;
    }
    if app.has_pending_session_operation() {
        app.status =
            "Wait for the current session operation to finish before changing its name".to_owned();
        return true;
    }
    if !session_takes_settings(app) {
        app.status = "Session names are available once the session is ready".to_owned();
        return true;
    }
    let Some(name) = request.name.as_deref() else {
        if app.rename_prefill {
            app.status = "Session name cannot be empty · Esc cancels".to_owned();
        } else {
            open_session_rename(app);
        }
        return true;
    };
    // A local session's worker reads no request while its run goes on, so set the name through
    // the session's own handle, which keeps the change in order with what the run saves. A remote
    // session's Core answers at once, run or not.
    if app.state != RunState::Editing
        && let Some(live) = live
    {
        let (name, error) = match live.control.set(name) {
            Ok(()) => (live.control.get(), None),
            Err(error) => (None, Some(format!("{error:#}"))),
        };
        app.rename_prefill = false;
        let _ = live.event_tx.send((
            live.tab_id,
            UiEvent::SessionNameFinished {
                command: request.command,
                name,
                error,
                uncertain: false,
                changed: true,
            },
        ));
        return true;
    }
    match setting_tx.send(SessionSettingRequest::Name(request)) {
        Ok(()) => {
            app.rename_prefill = false;
            app.session_name_pending = true;
            app.status = "Setting session name…".to_owned();
        }
        Err(_) => {
            app.status = "Session unavailable · session name request was not sent".to_owned();
        }
    }
    true
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum ModelCommand {
    Open,
    Set { provider: String, model_id: String },
}

pub(crate) fn parse_tui_model_command(
    prompt: &str,
) -> Option<std::result::Result<ModelCommand, String>> {
    let trimmed = prompt.trim();
    let argument = trimmed.strip_prefix("/model")?;
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let argument = argument.trim();
    let usage =
        "Use /model to choose a model, or /model <provider>/<model-id> to switch this tab's model";
    if argument.is_empty() {
        return Some(Ok(ModelCommand::Open));
    }
    if argument.eq_ignore_ascii_case("help") {
        return Some(Err(usage.to_owned()));
    }
    if argument.chars().any(char::is_whitespace) {
        return Some(Err(format!(
            "{usage}; provider and model ID cannot contain spaces"
        )));
    }
    let Some((provider, model_id)) = argument.split_once('/') else {
        return Some(Err(format!("{usage}; expected provider/model-id")));
    };
    if provider.is_empty() || model_id.is_empty() {
        return Some(Err(format!("{usage}; provider and model ID are required")));
    }
    Some(Ok(ModelCommand::Set {
        provider: provider.to_owned(),
        model_id: model_id.to_owned(),
    }))
}

/// The provider and model id of a picker value, split at its first `/`.
pub(crate) fn model_picker_identity(value: &str) -> (&str, &str) {
    value.split_once('/').unwrap_or(("", value))
}

/// A model with the provider it comes from in parentheses, `claude-opus (anthropic)`, the way the
/// interface names every model. A model without a known provider is named alone.
pub(crate) fn model_with_provider(provider: &str, model: &str) -> String {
    let provider = sanitize_single_line(provider);
    let model = sanitize_single_line(model);
    if provider.is_empty() {
        model
    } else {
        format!("{model} ({provider})")
    }
}

/// [`model_with_provider`] for a `provider/model` value.
pub(crate) fn model_value_label(value: &str) -> String {
    let (provider, model) = model_picker_identity(value);
    model_with_provider(provider, model)
}

/// The words of a model id or name: lowercased and split on everything that is not a letter or
/// a digit, which is how pi compares a name against the id it restates.
fn split_model_label(value: &str) -> Vec<String> {
    value
        .to_lowercase()
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The model name when it has words the model id does not, and `None` when the name only restates
/// the id through different casing, separators, or a dropped namespace or version suffix.
pub(crate) fn distinct_model_name<'a>(value: &str, name: &'a str) -> Option<&'a str> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let (_, model_id) = model_picker_identity(value);
    let id_words = split_model_label(model_id);
    let compact_id = id_words.concat();
    // A single-character word must match a whole id token: `4` is not covered by `claude-45`.
    let covered = |word: &str| {
        id_words.iter().any(|token| token == word)
            || (word.chars().count() > 1 && compact_id.contains(word))
    };
    if split_model_label(name).iter().all(|word| covered(word)) {
        None
    } else {
        Some(name)
    }
}

/// The positions in the scoped-models editor's rows the query keeps, in row order.
///
/// A row matches on its id, provider and name, the text pi's scope selector searches. An empty
/// query keeps every row, and the rows stay in scope order, so a filter never reorders the scope.
pub(crate) fn filtered_scoped_models_indices(
    items: &[ScopedModelsEditorItem],
    query: &str,
) -> Vec<usize> {
    let query = query.trim();
    if query.is_empty() {
        return (0..items.len()).collect();
    }
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            autocomplete_fuzzy_score(&scoped_models_search_text(item), query).is_some()
        })
        .map(|(index, _)| index)
        .collect()
}

/// pi's search text for one scoped model: the id, the provider, the joined key and the name.
fn scoped_models_search_text(item: &ScopedModelsEditorItem) -> String {
    let name = item.name.trim();
    let name = if name.is_empty() {
        String::new()
    } else {
        format!(" {name}")
    };
    format!(
        "{} {} {} {} {}{}",
        item.model_id, item.provider, item.key, item.provider, item.model_id, name
    )
}

/// pi's search text for one model: the provider and the id separately and joined, the name, and
/// the `default` word a default model answers to.
fn model_picker_search_text(item: &PromptAutocompleteItem, default_model: Option<&str>) -> String {
    let (provider, model_id) = model_picker_identity(&item.value);
    let mut text = format!("{provider} {} {provider} {model_id}", item.value);
    let name = item.description.trim();
    if !name.is_empty() {
        text.push(' ');
        text.push_str(name);
    }
    if Some(item.value.as_str()) == default_model {
        text.push_str(" default");
    }
    text
}

/// Whether `query` is a prefix of `default`, the queries pi answers with the default model ahead
/// of the other matches.
fn is_default_model_query(query: &str) -> bool {
    let query = query.trim().to_lowercase();
    !query.is_empty() && "default".starts_with(&query)
}

/// The empty-query order of one model: the current model first, the default model second, then the
/// provider and the value.
fn model_picker_priority(
    item: &PromptAutocompleteItem,
    current_model: Option<&str>,
    default_model: Option<&str>,
) -> (bool, bool, String, String) {
    let value = item.value.as_str();
    let (provider, _) = model_picker_identity(value);
    (
        Some(value) != current_model,
        Some(value) != default_model,
        provider.to_lowercase(),
        value.to_lowercase(),
    )
}

/// The positions of the model items the picker shows, in display order.
///
/// The picker keeps these indices and rebuilds them only when its query, scope or items change, so
/// drawing a frame or pressing a key does not filter and sort the whole catalog again.
pub(crate) fn filtered_model_picker_indices(
    items: &[PromptAutocompleteItem],
    query: &str,
    scope: ModelScope,
    scoped_models: &[ScopedModel],
    current_model: Option<&str>,
    default_model: Option<&str>,
) -> Vec<usize> {
    let query = query.trim();
    let active = items
        .iter()
        .enumerate()
        .filter(|(_, item)| match scope {
            ModelScope::All => true,
            ModelScope::Scoped => scoped_models
                .iter()
                .any(|model| item.value == scoped_model_key(&model.provider, &model.model_id)),
        })
        .collect::<Vec<_>>();
    if query.is_empty() {
        let mut ordered = active;
        ordered.sort_by(|(_, left), (_, right)| {
            model_picker_priority(left, current_model, default_model).cmp(&model_picker_priority(
                right,
                current_model,
                default_model,
            ))
        });
        return ordered
            .into_iter()
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
    }
    let mut matches = active
        .iter()
        .filter_map(|(index, item)| {
            autocomplete_fuzzy_score(&model_picker_search_text(item, default_model), query)
                .map(|score| (score, item.value.to_lowercase(), *index))
        })
        .collect::<Vec<_>>();
    matches.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    let matched = matches
        .into_iter()
        .map(|(_, _, index)| index)
        .collect::<Vec<_>>();
    if !is_default_model_query(query) {
        return matched;
    }
    // A `default` query answers with the default model ahead of the fuzzy matches.
    let mut ordered = active
        .into_iter()
        .filter(|(_, item)| Some(item.value.as_str()) == default_model)
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    ordered.extend(
        matched
            .into_iter()
            .filter(|index| Some(items[*index].value.as_str()) != default_model),
    );
    ordered
}

/// The model items the picker shows, in display order.
///
/// The picker itself reads its cached `filtered` indices; the tests that compare against the
/// frozen renderer still build the list here.
#[cfg(test)]
pub(crate) fn filtered_model_picker_items<'a>(
    items: &'a [PromptAutocompleteItem],
    query: &str,
    scope: ModelScope,
    scoped_models: &[ScopedModel],
    current_model: Option<&str>,
    default_model: Option<&str>,
) -> Vec<&'a PromptAutocompleteItem> {
    filtered_model_picker_indices(
        items,
        query,
        scope,
        scoped_models,
        current_model,
        default_model,
    )
    .into_iter()
    .map(|index| &items[index])
    .collect()
}

fn model_switch_blocker(app: &App) -> Option<String> {
    if app.is_view_only() {
        return Some("View-only guest · model changes are disabled".to_owned());
    }
    if app.has_pending_session_operation() {
        return Some(
            "Wait for the current session operation to finish before switching models".to_owned(),
        );
    }
    if !session_takes_settings(app) {
        return Some("Model changes are available once the session is ready".to_owned());
    }
    None
}

/// Whether the session is there to take a choice of model, thinking level or name: idle, or in
/// a run the choice waits for or goes around. A tab still connecting, or whose session is gone,
/// takes none.
fn session_takes_settings(app: &App) -> bool {
    matches!(
        app.state,
        RunState::Editing
            | RunState::Running
            | RunState::AwaitingInteraction
            | RunState::Cancelling
    )
}

/// Whether a model chosen now waits for the session's run to end. A run keeps the model it
/// started with to its end, so the agent's work is not changed under it; the choice is the next
/// run's.
fn model_switch_waits_for_run(app: &App) -> bool {
    app.state != RunState::Editing
        || app
            .current_interaction()
            .is_some_and(|request| !request.is_deferred())
}

/// Keep `provider`/`model_id` at `speed` for the next run, or forget the choice that was kept
/// when it is the model the session already uses.
fn keep_model_for_next_run(app: &mut App, provider: &str, model_id: &str, speed: ModelSpeed) {
    let value = format!("{provider}/{model_id}");
    let current = app.current_model_value.as_deref() == Some(value.as_str())
        && app.model_speed.unwrap_or(ModelSpeed::Standard) == speed;
    if current {
        app.next_run_model = None;
        app.status = format!("The next run stays on {value}");
        return;
    }
    let fast = if speed == ModelSpeed::Fast {
        " · Fast"
    } else {
        ""
    };
    app.status = format!("The next run uses {value}{fast} · this one finishes on its model");
    app.next_run_model = Some(crate::NextRunModel { value, speed });
}

/// Send the model kept for the next run, once the run before it has ended.
pub(crate) fn switch_to_next_run_model(
    app: &mut App,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    next: crate::NextRunModel,
) {
    let (provider, model_id) = model_picker_identity(&next.value);
    send_model_switch(
        app,
        setting_tx,
        format!("/model {}", next.value),
        provider.to_owned(),
        model_id.to_owned(),
        next.speed,
    );
}

pub(crate) fn open_model_picker(app: &mut App) {
    if app.access_panel.is_some() {
        app.status = "Close the access panel before choosing a model".to_owned();
        return;
    }
    if let Some(message) = model_switch_blocker(app) {
        app.status = message;
        return;
    }
    let items = app.model_autocomplete_items.clone();
    if items.is_empty() {
        app.status = if app.needs_login {
            "No models are available until you sign in · run /login to sign in to a provider"
                .to_owned()
        } else {
            "No models are available for this session".to_owned()
        };
        return;
    }
    let scope = if app.scoped_models.is_empty() {
        ModelScope::All
    } else {
        ModelScope::Scoped
    };
    app.default_model_value = preferences::default_model(&theme::settings_path());
    let mut picker = ModelPicker::new(
        items,
        LineEditor::default(),
        0,
        scope,
        &app.scoped_models,
        app.current_model_value.as_deref(),
        app.default_model_value.as_deref(),
    );
    picker.selected = app
        .current_model_value
        .as_deref()
        .and_then(|current| picker.filtered_position(current))
        .unwrap_or(0);
    app.model_picker_scope = scope;
    app.model_picker = Some(picker);
    app.cancel_prompt_autocomplete();
    app.scroll_from_bottom = 0;
    app.status = "Select a model".to_owned();
    app.spawn_model_catalog_refresh();
}

/// Save the picker's selected `provider/model` as the user's `defaultModel` setting.
pub(crate) fn save_default_model_value(app: &mut App, settings_path: &Path, value: &str) {
    app.default_model_value = Some(value.to_owned());
    let saved = preferences::persist_nested_value(settings_path, &["defaultModel"], json!(value));
    let label = model_value_label(value);
    app.status = match saved {
        Ok(()) => format!("Default model: {label}"),
        Err(error) => format!(
            "Default model: {label} · settings save failed: {}",
            sanitize_terminal_text(&format!("{error:#}"))
        ),
    };
}

pub(crate) fn select_tui_model(
    app: &mut App,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    value: &str,
    speed: ModelSpeed,
) {
    let (provider, model_id) = model_picker_identity(value);
    request_tui_model(
        app,
        setting_tx,
        format!("/model {value}"),
        provider.to_owned(),
        model_id.to_owned(),
        speed,
    );
}

pub(crate) fn handle_tui_model_command(
    app: &mut App,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    prompt: &str,
) -> bool {
    let Some(parsed) = parse_tui_model_command(prompt) else {
        return false;
    };
    let (provider, model_id) = match parsed {
        Ok(ModelCommand::Open) => {
            open_model_picker(app);
            clear_submitted_command(app, prompt);
            return true;
        }
        Ok(ModelCommand::Set { provider, model_id }) => (provider, model_id),
        Err(message) => {
            app.status = message;
            return true;
        }
    };
    request_tui_model(
        app,
        setting_tx,
        prompt.trim().to_owned(),
        provider,
        model_id,
        ModelSpeed::Standard,
    );
    true
}

fn request_tui_model(
    app: &mut App,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    command: String,
    provider: String,
    model_id: String,
    speed: ModelSpeed,
) {
    if let Some(message) = model_switch_blocker(app) {
        app.status = message;
        return;
    }
    if model_switch_waits_for_run(app) {
        keep_model_for_next_run(app, &provider, &model_id, speed);
        clear_submitted_command(app, &command);
        return;
    }
    send_model_switch(app, setting_tx, command, provider, model_id, speed);
}

/// Ask the session to switch to `provider`/`model_id` now.
fn send_model_switch(
    app: &mut App,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    command: String,
    provider: String,
    model_id: String,
    speed: ModelSpeed,
) {
    // A choice made now replaces one kept for after the run.
    app.next_run_model = None;
    match setting_tx.send(SessionSettingRequest::Model(ModelSwitchRequest {
        command,
        provider: provider.clone(),
        model_id: model_id.clone(),
        speed,
    })) {
        Ok(()) => {
            app.model_switch_pending = true;
            let speed = if speed == ModelSpeed::Fast {
                " · Fast"
            } else {
                ""
            };
            app.status = format!("Switching model to {provider}/{model_id}{speed}…");
        }
        Err(_) => {
            app.status = "Session unavailable · model switch was not sent".to_owned();
        }
    }
}

pub(crate) enum ThinkingCommand {
    Show,
    Set(ThinkingSelection),
}

pub(crate) fn parse_tui_thinking_command(
    prompt: &str,
) -> Option<std::result::Result<ThinkingCommand, String>> {
    let trimmed = prompt.trim();
    let argument = trimmed
        .strip_prefix("/thinking")
        .or_else(|| trimmed.strip_prefix("/think"))?;
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let argument = argument.trim();
    if argument.is_empty() {
        return Some(Ok(ThinkingCommand::Show));
    }
    let usage = "Use /thinking <off|minimal|low|medium|high|xhigh|max> to set reasoning effort";
    if argument.chars().any(char::is_whitespace) {
        return Some(Err(format!("{usage}; provide exactly one level")));
    }
    let selection = match argument.to_ascii_lowercase().as_str() {
        "off" => ThinkingSelection::Off,
        "minimal" => ThinkingSelection::Level(ThinkingLevel::Minimal),
        "low" => ThinkingSelection::Level(ThinkingLevel::Low),
        "medium" => ThinkingSelection::Level(ThinkingLevel::Medium),
        "high" => ThinkingSelection::Level(ThinkingLevel::High),
        "xhigh" => ThinkingSelection::Level(ThinkingLevel::Xhigh),
        "max" => ThinkingSelection::Level(ThinkingLevel::Max),
        _ => return Some(Err(format!("{usage}; unknown level {argument:?}"))),
    };
    Some(Ok(ThinkingCommand::Set(selection)))
}

pub(crate) fn thinking_selection_label(selection: ThinkingSelection) -> &'static str {
    match selection {
        ThinkingSelection::Unspecified => "provider default",
        ThinkingSelection::Off => "off",
        ThinkingSelection::Level(ThinkingLevel::Minimal) => "minimal",
        ThinkingSelection::Level(ThinkingLevel::Low) => "low",
        ThinkingSelection::Level(ThinkingLevel::Medium) => "medium",
        ThinkingSelection::Level(ThinkingLevel::High) => "high",
        ThinkingSelection::Level(ThinkingLevel::Xhigh) => "xhigh",
        ThinkingSelection::Level(ThinkingLevel::Max) => "max",
    }
}

pub(crate) fn parse_thinking_level_name(level: &str) -> Option<ThinkingSelection> {
    match level {
        "off" => Some(ThinkingSelection::Off),
        "minimal" => Some(ThinkingSelection::Level(ThinkingLevel::Minimal)),
        "low" => Some(ThinkingSelection::Level(ThinkingLevel::Low)),
        "medium" => Some(ThinkingSelection::Level(ThinkingLevel::Medium)),
        "high" => Some(ThinkingSelection::Level(ThinkingLevel::High)),
        "xhigh" => Some(ThinkingSelection::Level(ThinkingLevel::Xhigh)),
        "max" => Some(ThinkingSelection::Level(ThinkingLevel::Max)),
        _ => None,
    }
}

pub(crate) fn thinking_theme_token(selection: ThinkingSelection) -> &'static str {
    match selection {
        ThinkingSelection::Unspecified | ThinkingSelection::Off => "thinkingOff",
        ThinkingSelection::Level(ThinkingLevel::Minimal) => "thinkingMinimal",
        ThinkingSelection::Level(ThinkingLevel::Low) => "thinkingLow",
        ThinkingSelection::Level(ThinkingLevel::Medium) => "thinkingMedium",
        ThinkingSelection::Level(ThinkingLevel::High) => "thinkingHigh",
        ThinkingSelection::Level(ThinkingLevel::Xhigh) => "thinkingXhigh",
        ThinkingSelection::Level(ThinkingLevel::Max) => "thinkingMax",
    }
}

pub(crate) fn rpc_thinking_selection(level: Option<RpcThinkingLevel>) -> ThinkingSelection {
    match level {
        None => ThinkingSelection::Unspecified,
        Some(RpcThinkingLevel::Off) => ThinkingSelection::Off,
        Some(RpcThinkingLevel::Minimal) => ThinkingSelection::Level(ThinkingLevel::Minimal),
        Some(RpcThinkingLevel::Low) => ThinkingSelection::Level(ThinkingLevel::Low),
        Some(RpcThinkingLevel::Medium) => ThinkingSelection::Level(ThinkingLevel::Medium),
        Some(RpcThinkingLevel::High) => ThinkingSelection::Level(ThinkingLevel::High),
        Some(RpcThinkingLevel::Xhigh) => ThinkingSelection::Level(ThinkingLevel::Xhigh),
        Some(RpcThinkingLevel::Max) => ThinkingSelection::Level(ThinkingLevel::Max),
    }
}

pub(crate) fn rpc_thinking_level(selection: ThinkingSelection) -> Option<RpcThinkingLevel> {
    match selection {
        ThinkingSelection::Unspecified => None,
        ThinkingSelection::Off => Some(RpcThinkingLevel::Off),
        ThinkingSelection::Level(ThinkingLevel::Minimal) => Some(RpcThinkingLevel::Minimal),
        ThinkingSelection::Level(ThinkingLevel::Low) => Some(RpcThinkingLevel::Low),
        ThinkingSelection::Level(ThinkingLevel::Medium) => Some(RpcThinkingLevel::Medium),
        ThinkingSelection::Level(ThinkingLevel::High) => Some(RpcThinkingLevel::High),
        ThinkingSelection::Level(ThinkingLevel::Xhigh) => Some(RpcThinkingLevel::Xhigh),
        ThinkingSelection::Level(ThinkingLevel::Max) => Some(RpcThinkingLevel::Max),
    }
}

fn open_thinking_picker(app: &mut App) {
    let items = if app.thinking_autocomplete_items.is_empty() {
        prompt_model_thinking_items(false, None)
    } else {
        app.thinking_autocomplete_items.clone()
    };
    let current = match app.thinking_selection {
        ThinkingSelection::Unspecified => None,
        selection => Some(thinking_selection_label(selection)),
    };
    let selected = current
        .and_then(|current| items.iter().position(|item| item.value == current))
        .unwrap_or(0);
    app.thinking_picker = Some(ThinkingPicker { items, selected });
    app.cancel_prompt_autocomplete();
    app.scroll_from_bottom = 0;
    app.status = format!(
        "Thinking level · current: {}",
        thinking_selection_label(app.thinking_selection)
    );
}

pub(crate) fn close_thinking_picker(app: &mut App) {
    app.thinking_picker = None;
    app.status = format!(
        "Thinking level: {} · Enter opens the level selector",
        thinking_selection_label(app.thinking_selection)
    );
}

pub(crate) fn request_thinking_selection(
    app: &mut App,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    selection: ThinkingSelection,
    command: &str,
) -> bool {
    if app.is_view_only() {
        app.status = "View-only guest · thinking level changes are disabled".to_owned();
        return false;
    }
    if app.has_pending_session_operation() {
        app.status =
            "Wait for the current session operation to finish before changing it".to_owned();
        return false;
    }
    if !session_takes_settings(app) {
        app.status = "Thinking level changes are available once the session is ready".to_owned();
        return false;
    }
    // As with a model: the run keeps the level it started with, and this one is the next run's.
    if model_switch_waits_for_run(app) {
        let label = thinking_selection_label(selection);
        if selection == app.thinking_selection {
            app.next_run_thinking = None;
            app.status = format!("The next run stays on thinking level {label}");
        } else {
            app.next_run_thinking = Some(selection);
            app.status =
                format!("The next run uses thinking level {label} · this one keeps its level");
        }
        clear_submitted_command(app, command);
        return true;
    }
    send_thinking_selection(app, setting_tx, selection, command)
}

/// Ask the session to use thinking `selection` now.
pub(crate) fn send_thinking_selection(
    app: &mut App,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    selection: ThinkingSelection,
    command: &str,
) -> bool {
    // A level chosen now replaces one kept for after the run.
    app.next_run_thinking = None;
    match setting_tx.send(SessionSettingRequest::Thinking(ThinkingLevelRequest {
        command: command.to_owned(),
        selection,
    })) {
        Ok(()) => {
            app.thinking_switch_pending = true;
            app.status = format!(
                "Setting thinking level to {}…",
                thinking_selection_label(selection)
            );
            true
        }
        Err(_) => {
            app.status = "Session unavailable · thinking level change was not sent".to_owned();
            false
        }
    }
}

pub(crate) fn thinking_save_status(selection: ThinkingSelection, settings_path: &Path) -> String {
    if selection == ThinkingSelection::Unspecified {
        return format!(
            "Thinking level is {} for this session · choose an explicit level before saving it as the defaultThinkingLevel setting",
            thinking_selection_label(selection)
        );
    }
    let level = thinking_selection_label(selection);
    match preferences::persist_nested_value(settings_path, &["defaultThinkingLevel"], json!(level))
    {
        Ok(()) => format!("Thinking level {level} · saved as the defaultThinkingLevel setting"),
        Err(error) => format!(
            "Thinking level {level} · settings save failed: {}",
            sanitize_terminal_text(&format!("{error:#}"))
        ),
    }
}

pub(crate) fn handle_tui_thinking_command(
    app: &mut App,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    prompt: &str,
) -> bool {
    let Some(parsed) = parse_tui_thinking_command(prompt) else {
        return false;
    };
    let raw_command = prompt.trim().to_owned();
    let selection = match parsed {
        Ok(ThinkingCommand::Show) => {
            open_thinking_picker(app);
            if app.prompt_matches(&raw_command) {
                app.clear_prompt_text();
                app.cursor = 0;
                app.exit_prompt_history_browsing();
                app.reset_prompt_undo_after_submit();
            }
            return true;
        }
        Ok(ThinkingCommand::Set(selection)) => selection,
        Err(message) => {
            app.status = message;
            return true;
        }
    };
    request_thinking_selection(app, setting_tx, selection, prompt.trim());
    true
}

pub(crate) fn cycle_tui_model(
    app: &mut App,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    direction: ModelCycleDirection,
) {
    if app.is_view_only() {
        app.status = "View-only guest · model changes are disabled".to_owned();
        return;
    }
    if app.has_pending_session_operation() {
        app.status =
            "Wait for the current session operation to finish before cycling models".to_owned();
        return;
    }
    if app.state != RunState::Editing || app.current_interaction().is_some() {
        app.status =
            "Model cycling is available after the current turn and interaction settle".to_owned();
        return;
    }
    match setting_tx.send(SessionSettingRequest::CycleModel(direction)) {
        Ok(()) => {
            app.model_switch_pending = true;
            app.status = match direction {
                ModelCycleDirection::Forward => "Cycling model…".to_owned(),
                ModelCycleDirection::Backward => "Cycling model backward…".to_owned(),
            };
        }
        Err(_) => {
            app.status = "Session unavailable · model cycle was not sent".to_owned();
        }
    }
}

pub(crate) fn cycle_tui_thinking_level(
    app: &mut App,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
) {
    if app.is_view_only() {
        app.status = "View-only guest · thinking level changes are disabled".to_owned();
        return;
    }
    if app.has_pending_session_operation() {
        app.status =
            "Wait for the current session operation to finish before cycling thinking levels"
                .to_owned();
        return;
    }
    if app.state != RunState::Editing || app.current_interaction().is_some() {
        app.status =
            "Thinking level changes are available after the current turn and interaction settle"
                .to_owned();
        return;
    }
    match setting_tx.send(SessionSettingRequest::CycleThinkingLevel) {
        Ok(()) => {
            app.thinking_switch_pending = true;
            app.status = "Cycling thinking level…".to_owned();
        }
        Err(_) => {
            app.status = "Session unavailable · thinking level cycle was not sent".to_owned();
        }
    }
}

pub(crate) enum AgentSettingCommand {
    Show(AutoAgentSetting),
    Set(AutoAgentSetting, bool),
}

pub(crate) fn parse_tui_agent_setting_command(
    prompt: &str,
) -> Option<std::result::Result<AgentSettingCommand, String>> {
    let trimmed = prompt.trim();
    let (argument, setting) = [
        ("/auto-compact", AutoAgentSetting::Compaction),
        ("/auto-retry", AutoAgentSetting::Retry),
    ]
    .into_iter()
    .find_map(|(prefix, setting)| {
        let argument = trimmed.strip_prefix(prefix)?;
        if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
            return None;
        }
        Some((argument.trim(), setting))
    })?;
    if argument.is_empty() {
        return Some(Ok(AgentSettingCommand::Show(setting)));
    }
    if argument.chars().any(char::is_whitespace) {
        return Some(Err(
            "Use /auto-compact [on|off] or /auto-retry [on|off]".to_string()
        ));
    }
    let enabled = match argument.to_ascii_lowercase().as_str() {
        "on" => true,
        "off" => false,
        _ => {
            return Some(Err(
                "Use /auto-compact [on|off] or /auto-retry [on|off]".to_string()
            ));
        }
    };
    Some(Ok(AgentSettingCommand::Set(setting, enabled)))
}

pub(crate) fn handle_tui_agent_setting_command(
    app: &mut App,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    prompt: &str,
    sync_id: u64,
) -> bool {
    let Some(parsed) = parse_tui_agent_setting_command(prompt) else {
        return false;
    };
    let raw_command = prompt.trim().to_owned();
    let (setting, enabled) = match parsed {
        Ok(AgentSettingCommand::Show(setting)) => {
            let enabled = match setting {
                AutoAgentSetting::Compaction => app.auto_compaction_enabled,
                AutoAgentSetting::Retry => app.auto_retry_enabled,
            };
            app.status = format!(
                "{}: {} · use /{} on|off to change",
                setting.label(),
                if enabled { "on" } else { "off" },
                match setting {
                    AutoAgentSetting::Compaction => "auto-compact",
                    AutoAgentSetting::Retry => "auto-retry",
                }
            );
            if app.prompt_matches(&raw_command) {
                app.clear_prompt_text();
                app.cursor = 0;
                app.exit_prompt_history_browsing();
                app.reset_prompt_undo_after_submit();
            }
            return true;
        }
        Ok(AgentSettingCommand::Set(setting, enabled)) => (setting, enabled),
        Err(message) => {
            app.status = message;
            return true;
        }
    };
    if app.is_view_only() {
        app.status = format!("View-only guest · {} changes are disabled", setting.label());
        return true;
    }
    if app.has_pending_session_operation() {
        app.status =
            "Wait for the current session operation to finish before changing it".to_owned();
        return true;
    }
    if let Some(pending) = app.shared_agent_setting_pending {
        app.status = format!(
            "Wait for {} to settle in Tab {} before changing shared settings",
            pending.setting.label(),
            pending.owner_tab_id
        );
        return true;
    }
    if app.state != RunState::Editing || app.current_interaction().is_some() {
        app.status = "Session settings are available after the current turn and interaction settle"
            .to_owned();
        return true;
    }
    match setting_tx.send(SessionSettingRequest::Agent(AgentSettingRequest {
        command: raw_command,
        sync_id,
        setting,
        enabled,
    })) {
        Ok(()) => {
            app.agent_setting_pending = Some(setting);
            app.agent_setting_sync_id = Some(sync_id);
            app.status = format!(
                "Setting {} to {}…",
                setting.label(),
                if enabled { "on" } else { "off" }
            );
        }
        Err(_) => {
            app.status = "Session unavailable · setting change was not sent".to_owned();
        }
    }
    true
}

/// Record an accepted auto-compaction/auto-retry change as its settings.json
/// default; the TUI keeps its own copy and does not reload from the file.
pub(crate) fn save_agent_setting_default(app: &mut App, setting: AutoAgentSetting, enabled: bool) {
    let section = match setting {
        AutoAgentSetting::Compaction => "compaction",
        AutoAgentSetting::Retry => "retry",
    };
    if let Err(error) = preferences::persist_nested_value(
        &theme::settings_path(),
        &[section, "enabled"],
        json!(enabled),
    ) {
        app.status.push_str(&format!(
            " · settings save failed: {}",
            sanitize_terminal_text(&format!("{error:#}"))
        ));
    }
}

pub(crate) fn parse_tui_manual_compaction_command(prompt: &str) -> Option<ManualCompactionRequest> {
    let command = prompt.trim();
    let rest = command.strip_prefix("/compact")?;
    if !rest.is_empty() && !rest.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let instructions = rest.trim();
    Some(ManualCompactionRequest {
        command: command.to_owned(),
        custom_instructions: (!instructions.is_empty()).then(|| instructions.to_owned()),
    })
}

pub(crate) fn handle_tui_manual_compaction_command(
    app: &mut App,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    prompt: &str,
) -> bool {
    let Some(request) = parse_tui_manual_compaction_command(prompt) else {
        return false;
    };
    if let Some(reason) = manual_compaction_blocker(app) {
        app.status = reason.to_owned();
        return true;
    }
    match setting_tx.send(SessionSettingRequest::Compact(request)) {
        Ok(()) => {
            app.manual_compaction_pending = true;
            app.status = "Compacting context… · Esc or Ctrl+C to interrupt".to_owned();
        }
        Err(_) => {
            app.status = "Session unavailable · manual compaction was not sent".to_owned();
        }
    }
    true
}

pub(crate) fn manual_compaction_blocker(app: &App) -> Option<&'static str> {
    if app.is_view_only() {
        Some("View-only guest · manual compaction is disabled")
    } else if app.has_pending_session_operation() {
        Some("Wait for the current session operation to finish before compacting")
    } else if app.state != RunState::Editing || app.current_interaction().is_some() {
        Some("Manual compaction is available after the current turn settles")
    } else {
        None
    }
}

pub(crate) fn handle_tui_queue_input_command(
    app: &mut App,
    queue_tx: &mpsc::UnboundedSender<QueuedInputRequest>,
    prompt: &str,
    arguments: &str,
    remote: bool,
    mode: QueueInputMode,
) -> bool {
    if app.state != RunState::Running {
        app.status = format!("{} requires an active turn", mode.command());
        clear_submitted_command(app, prompt);
        return true;
    }
    let message = arguments.trim();
    if message.is_empty() {
        app.status = format!(
            "Use {} <message> while the agent is running",
            mode.command()
        );
        return true;
    }
    send_tui_queued_input(
        app,
        queue_tx,
        remote,
        mode,
        message.to_owned(),
        prompt.to_owned(),
    )
}

fn send_tui_queued_input(
    app: &mut App,
    queue_tx: &mpsc::UnboundedSender<QueuedInputRequest>,
    remote: bool,
    mode: QueueInputMode,
    message: String,
    command: String,
) -> bool {
    if remote {
        if message.len() > MAX_WEBSOCKET_MESSAGE_BYTES {
            app.status = format!(
                "Remote queued input exceeds the {} MiB WebSocket request limit; shorten it or remove attachments.",
                MAX_WEBSOCKET_MESSAGE_BYTES / (1024 * 1024)
            );
            return true;
        }
        let id = Some("x".repeat(MAX_TUI_RPC_CORRELATION_ID_BYTES));
        let images = rpc_image_values(&app.pending_images);
        let command = match mode {
            QueueInputMode::Steer => RpcCommand::Steer {
                id,
                message: message.clone(),
                images,
            },
            QueueInputMode::FollowUp => RpcCommand::FollowUp {
                id,
                message: message.clone(),
                images,
            },
        };
        if let Some(error) = remote_record_size_error(&RpcInputRecord::Command(command)) {
            app.status = error;
            return true;
        }
    }
    let request = QueuedInputRequest {
        mode,
        command: command.clone(),
        message,
        images: app.pending_images.clone(),
        image_source_bytes: app.pending_image_source_bytes,
    };
    match queue_tx.send(request.clone()) {
        Ok(()) => {
            app.pending_queue_inputs.push(request);
            app.add_prompt_history(&command);
            app.clear_prompt_text();
            app.cursor = 0;
            app.pending_images.clear();
            app.pending_image_source_bytes = 0;
            app.exit_prompt_history_browsing();
            app.reset_prompt_undo_after_submit();
            app.status = format!("Queueing {} input…", mode.label());
        }
        Err(_) => {
            app.status = "Session unavailable · queued input was not sent".to_owned();
        }
    }
    true
}

pub(crate) fn queue_follow_up_prompt(
    app: &mut App,
    queue_tx: &mpsc::UnboundedSender<QueuedInputRequest>,
    remote: bool,
) -> bool {
    if app.state != RunState::Running {
        return false;
    }
    let message = app.expanded_prompt().trim().to_owned();
    if message.is_empty() {
        app.status = "Type a follow-up message before queueing".to_owned();
        return true;
    }
    send_tui_queued_input(
        app,
        queue_tx,
        remote,
        QueueInputMode::FollowUp,
        message.clone(),
        message,
    )
}

/// Queue a steering message for the current turn. Pi's Enter while streaming
/// uses the steer queue; Alt+Enter remains the follow-up queue.
pub(crate) fn queue_steer_prompt(
    app: &mut App,
    queue_tx: &mpsc::UnboundedSender<QueuedInputRequest>,
    remote: bool,
) -> bool {
    if app.state != RunState::Running {
        return false;
    }
    let message = app.expanded_prompt().trim().to_owned();
    if message.is_empty() {
        app.status = "Type a steering message before queueing".to_owned();
        return true;
    }
    send_tui_queued_input(
        app,
        queue_tx,
        remote,
        QueueInputMode::Steer,
        message.clone(),
        message,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records the writes and flushes a clipboard sequence performs.
    #[derive(Default)]
    struct RecordingWriter {
        written: Vec<u8>,
        flushes: usize,
    }

    impl Write for RecordingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.written.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            Ok(())
        }
    }

    struct BrokenWriter;

    impl Write for BrokenWriter {
        fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "no terminal"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn clipboard_mode_uses_the_tui_environment_and_accepts_explicit_overrides() {
        let mode_for = |vars: &[(&str, &str)], is_linux: bool| {
            clipboard_mode_for_platform(
                |name| {
                    vars.iter()
                        .find_map(|(key, value)| (*key == name).then(|| OsString::from(value)))
                },
                is_linux,
            )
        };
        assert_eq!(
            mode_for(&[], false),
            ClipboardMode::SystemWithTerminalFallback
        );
        assert_eq!(
            mode_for(&[("SSH_CONNECTION", "")], false),
            ClipboardMode::SystemWithTerminalFallback
        );
        assert_eq!(mode_for(&[], true), ClipboardMode::Terminal);
        for display_marker in [
            ("DISPLAY", ":0"),
            ("WAYLAND_DISPLAY", "wayland-0"),
            ("TERMUX_VERSION", "0.118"),
            ("WSL_DISTRO_NAME", "Ubuntu"),
        ] {
            assert_eq!(
                mode_for(&[display_marker], true),
                ClipboardMode::SystemWithTerminalFallback
            );
        }
        for marker in [
            "SSH_CONNECTION",
            "SSH_CLIENT",
            "SSH_TTY",
            "MOSH_CONNECTION",
            "VSCODE_IPC_HOOK_CLI",
            "CODESPACES",
            "REMOTE_CONTAINERS",
        ] {
            assert_eq!(
                mode_for(
                    &[
                        (marker, "present"),
                        ("DISPLAY", ":0"),
                        ("VANORA_CLIPBOARD", "auto")
                    ],
                    true
                ),
                ClipboardMode::Terminal
            );
        }
        assert_eq!(
            mode_for(
                &[
                    (
                        "BROWSER",
                        "/usr/lib/code-server/lib/vscode/bin/helpers/browser.sh"
                    ),
                    ("DISPLAY", ":0"),
                ],
                true
            ),
            ClipboardMode::Terminal
        );
        assert_eq!(
            mode_for(&[("PI_CLIPBOARD_OSC52", "1"), ("DISPLAY", ":0")], true),
            ClipboardMode::Terminal
        );
        assert_eq!(
            mode_for(
                &[
                    ("WEZTERM_UNIX_SOCKET", "/run/user/1000/wezterm/sock"),
                    ("DISPLAY", ":0"),
                ],
                true
            ),
            ClipboardMode::Terminal
        );
        assert_eq!(
            mode_for(
                &[
                    ("WEZTERM_UNIX_SOCKET", "/run/user/1000/wezterm/gui-sock-42"),
                    ("DISPLAY", ":0"),
                ],
                true
            ),
            ClipboardMode::SystemWithTerminalFallback
        );
        assert_eq!(
            mode_for(
                &[("TMUX", "present"), ("VANORA_CLIPBOARD", "terminal")],
                false
            ),
            ClipboardMode::Terminal
        );
        assert_eq!(
            mode_for(
                &[
                    ("SSH_TTY", "present"),
                    ("PI_CLIPBOARD_OSC52", "1"),
                    ("VSCODE_IPC_HOOK_CLI", "/tmp/vscode-ipc.sock"),
                    ("VANORA_CLIPBOARD", "system"),
                ],
                true
            ),
            ClipboardMode::System
        );
    }

    #[test]
    fn terminal_copy_skips_the_system_clipboard_and_reports_a_terminal_send() {
        let attempt = try_system_clipboard_copy(ClipboardMode::Terminal, || {
            panic!("terminal mode must not open the system clipboard")
        });
        let mut writer = RecordingWriter::default();
        let (status, delivery) =
            finish_clipboard_copy("selection", "你好", false, attempt, |text| {
                write_osc52_to(&mut writer, Osc52Transport::Tmux, text)
            });
        assert_eq!(writer.written, b"\x1b]52;c;5L2g5aW9\x07");
        assert_eq!(writer.flushes, 1);
        assert_eq!(delivery, ClipboardCopyDelivery::Terminal);
        assert_eq!(status, "Sent selection to the terminal clipboard (OSC 52)");
    }

    #[test]
    fn automatic_copy_falls_back_to_the_terminal_and_system_override_reports_the_error() {
        let blocked_system = || Err("X11 unavailable".to_owned());
        let attempt =
            try_system_clipboard_copy(ClipboardMode::SystemWithTerminalFallback, blocked_system);
        let (status, delivery) = finish_clipboard_copy("selection", "hi", false, attempt, |_| {
            Err("terminal unavailable".to_owned())
        });
        assert_eq!(delivery, ClipboardCopyDelivery::Failed);
        assert!(status.contains("X11 unavailable") && status.contains("terminal unavailable"));

        let attempt = try_system_clipboard_copy(ClipboardMode::System, blocked_system);
        let (status, delivery) = finish_clipboard_copy("selection", "hi", false, attempt, |_| {
            panic!("system override must not write to the terminal")
        });
        assert_eq!(delivery, ClipboardCopyDelivery::Failed);
        assert_eq!(status, "Could not copy the selection: X11 unavailable");
    }

    #[test]
    fn terminal_paste_uses_the_terminal_event_without_opening_the_system_clipboard() {
        let mut app = App::new("test-provider", None, "test-model", String::new(), None);
        assert_eq!(
            clipboard_paste_request(&mut app, ClipboardMode::System),
            Some(ClipboardPasteTarget::Prompt)
        );
        assert_eq!(
            clipboard_paste_request(&mut app, ClipboardMode::Terminal),
            None
        );
        assert_eq!(app.status, TERMINAL_PASTE_HINT);
        assert!(route_bracketed_paste(&mut app, "你好\nworld"));
        assert_eq!(app.prompt, "你好\nworld");
    }

    #[test]
    fn osc52_payload_is_base64_of_the_selected_bytes() {
        assert_eq!(
            osc52_sequence(Osc52Transport::Terminal, "hi"),
            "\x1b]52;c;aGk=\x07"
        );
        assert_eq!(
            osc52_sequence(Osc52Transport::Terminal, "hé"),
            format!("\x1b]52;c;{}\x07", STANDARD.encode("hé".as_bytes()))
        );
    }

    #[test]
    fn osc52_sends_bare_sequence_for_tmux_set_clipboard() {
        assert_eq!(
            osc52_sequence(Osc52Transport::Tmux, "hi"),
            "\x1b]52;c;aGk=\x07"
        );
    }

    #[test]
    fn osc52_wraps_the_payload_for_screen() {
        assert_eq!(
            osc52_sequence(Osc52Transport::Screen, "hi"),
            "\x1bP\x1b]52;c;aGk=\x07\x1b\\"
        );
    }

    #[test]
    fn osc52_keeps_empty_text_a_single_well_formed_sequence() {
        assert_eq!(
            osc52_sequence(Osc52Transport::Terminal, ""),
            "\x1b]52;c;\x07"
        );
        assert_eq!(osc52_sequence(Osc52Transport::Tmux, ""), "\x1b]52;c;\x07");
        assert_eq!(
            osc52_sequence(Osc52Transport::Screen, ""),
            "\x1bP\x1b]52;c;\x07\x1b\\"
        );
    }

    #[test]
    fn osc52_encodes_a_maximum_copy_as_one_unbroken_sequence() {
        // The largest text whose base64 payload fits the terminal limit.
        let text = "a".repeat(MAX_OSC52_TEXT_BYTES);
        assert_eq!(text.len(), MAX_OSC52_TEXT_BYTES);
        assert_eq!(
            STANDARD.encode(text.as_bytes()).len(),
            MAX_OSC52_ENCODED_BYTES
        );
        let encoded = STANDARD.encode(text.as_bytes());
        assert_eq!(
            osc52_sequence(Osc52Transport::Terminal, &text),
            format!("\x1b]52;c;{encoded}\x07")
        );
        assert!(!encoded.contains('\x1b') && !encoded.contains('\x07'));
        assert_eq!(
            osc52_sequence(Osc52Transport::Tmux, &text),
            format!("\x1b]52;c;{encoded}\x07")
        );
        assert_eq!(
            osc52_sequence(Osc52Transport::Screen, &text),
            format!("\x1bP\x1b]52;c;{encoded}\x07\x1b\\")
        );
    }

    #[test]
    fn osc52_transport_prefers_tmux_over_screen_and_defaults_to_the_terminal() {
        assert_eq!(osc52_transport(true, false), Osc52Transport::Tmux);
        assert_eq!(osc52_transport(false, true), Osc52Transport::Screen);
        assert_eq!(osc52_transport(false, false), Osc52Transport::Terminal);
        assert_eq!(
            osc52_transport(true, true),
            Osc52Transport::Tmux,
            "an inherited $STY must not hide a tmux session"
        );
    }

    #[test]
    fn osc52_write_flushes_the_wrapped_sequence() {
        let mut writer = RecordingWriter::default();
        assert!(
            !write_osc52_to(&mut writer, Osc52Transport::Screen, "hi").unwrap(),
            "a short payload is not truncated"
        );
        assert_eq!(writer.written, b"\x1bP\x1b]52;c;aGk=\x07\x1b\\");
        assert_eq!(writer.flushes, 1);
    }

    #[test]
    fn osc52_write_reports_a_terminal_write_failure() {
        let error = write_osc52_to(&mut BrokenWriter, Osc52Transport::Terminal, "hi").unwrap_err();
        assert!(
            error.starts_with("OSC 52 clipboard write failed"),
            "{error}"
        );
    }

    #[test]
    fn osc52_write_clips_the_payload_to_the_text_limit() {
        let text = "a".repeat(MAX_OSC52_TEXT_BYTES + 1);
        let mut writer = RecordingWriter::default();
        assert!(
            write_osc52_to(&mut writer, Osc52Transport::Terminal, &text).unwrap(),
            "an oversized payload is reported as truncated"
        );
        assert_eq!(
            String::from_utf8(writer.written.clone()).unwrap(),
            osc52_sequence(Osc52Transport::Terminal, &text[..MAX_OSC52_TEXT_BYTES])
        );
        assert!(STANDARD.encode(&text[..MAX_OSC52_TEXT_BYTES]).len() <= MAX_OSC52_ENCODED_BYTES);
        assert_eq!(writer.flushes, 1, "a clipped payload is still flushed once");

        let exact = "a".repeat(MAX_OSC52_TEXT_BYTES);
        let mut writer = RecordingWriter::default();
        assert!(!write_osc52_to(&mut writer, Osc52Transport::Terminal, &exact).unwrap());
        assert_eq!(
            String::from_utf8(writer.written).unwrap(),
            osc52_sequence(Osc52Transport::Terminal, &exact)
        );
    }

    #[test]
    fn osc52_clips_an_oversized_payload_on_a_character_boundary() {
        let mut payload = "a".repeat(MAX_OSC52_TEXT_BYTES - 1);
        payload.push('€');
        assert_eq!(payload.len(), MAX_OSC52_TEXT_BYTES + 2);

        let mut writer = RecordingWriter::default();
        assert!(write_osc52_to(&mut writer, Osc52Transport::Terminal, &payload).unwrap());
        let written = String::from_utf8(writer.written).unwrap();
        let encoded = written
            .strip_prefix("\x1b]52;c;")
            .and_then(|rest| rest.strip_suffix('\x07'))
            .expect("one bare OSC 52 sequence");
        let decoded = STANDARD.decode(encoded).unwrap();
        assert_eq!(
            decoded,
            "a".repeat(MAX_OSC52_TEXT_BYTES - 1).into_bytes(),
            "the three-byte character must be dropped whole, not split"
        );
    }

    #[test]
    fn osc52_keeps_the_tmux_and_screen_wrappers_around_a_clipped_payload() {
        let payload = "a".repeat(MAX_OSC52_TEXT_BYTES + 16);
        let clipped = &payload[..MAX_OSC52_TEXT_BYTES];

        let mut writer = RecordingWriter::default();
        write_osc52_to(&mut writer, Osc52Transport::Tmux, &payload).unwrap();
        assert_eq!(
            String::from_utf8(writer.written).unwrap(),
            osc52_sequence(Osc52Transport::Tmux, clipped)
        );
        assert!(
            osc52_sequence(Osc52Transport::Tmux, clipped).starts_with("\x1b]52;c;"),
            "tmux receives bare OSC 52 so default set-clipboard forwards it without allow-passthrough"
        );

        let mut writer = RecordingWriter::default();
        write_osc52_to(&mut writer, Osc52Transport::Screen, &payload).unwrap();
        assert_eq!(
            String::from_utf8(writer.written).unwrap(),
            osc52_sequence(Osc52Transport::Screen, clipped)
        );
        assert!(
            osc52_sequence(Osc52Transport::Screen, clipped).starts_with("\x1bP\x1b]52;c;"),
            "screen still needs the passthrough for a clipped payload"
        );
    }

    #[test]
    fn clipboard_text_is_clipped_on_a_character_boundary() {
        let mut text = "a".repeat(MAX_CLIPBOARD_BYTES - 1);
        text.push('€');
        assert!(truncate_clipboard_text(&mut text));
        assert_eq!(text.len(), MAX_CLIPBOARD_BYTES - 1);
        assert!(text.ends_with('a'), "the split character is gone whole");

        let mut exact = "a".repeat(MAX_CLIPBOARD_BYTES);
        assert!(!truncate_clipboard_text(&mut exact));
        assert_eq!(exact.len(), MAX_CLIPBOARD_BYTES);
    }

    #[test]
    fn clipboard_copy_request_clips_every_source_to_the_limit() {
        let exact = "ä".repeat(MAX_CLIPBOARD_BYTES / 2);
        assert_eq!(clipboard_copy_request(exact.clone(), false), (exact, false));

        // A transcript selection arrives with no limit of its own.
        let long = "ä".repeat(MAX_CLIPBOARD_BYTES);
        let (text, truncated) = clipboard_copy_request(long, false);
        assert_eq!(text.len(), MAX_CLIPBOARD_BYTES);
        assert_eq!(text.chars().count(), MAX_CLIPBOARD_BYTES / 2);
        assert!(truncated, "an oversized selection is reported as truncated");

        let (_, truncated) = clipboard_copy_request("hi".to_owned(), true);
        assert!(truncated, "a truncation the caller reported stays reported");
    }

    fn clipboard_tool_programs(tools: &[ClipboardTool]) -> Vec<&'static str> {
        tools.iter().map(|tool| tool.program).collect()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn clipboard_fallback_chain_puts_wl_copy_first_only_on_wayland() {
        assert_eq!(
            clipboard_tool_programs(&linux_clipboard_tools(true, false, false)),
            ["wl-copy", "xclip", "xsel"]
        );
        assert_eq!(
            clipboard_tool_programs(&linux_clipboard_tools(false, true, false)),
            ["xclip", "xsel"],
            "xclip and xsel cover X11 sessions"
        );
        assert_eq!(
            clipboard_tool_programs(&linux_clipboard_tools(false, false, true)),
            ["termux-clipboard-set"]
        );
        assert!(
            linux_clipboard_tools(false, false, false).is_empty(),
            "headless Linux without a display or Termux has no local clipboard helper"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn clipboard_fallback_chain_passes_the_clipboard_flags_to_the_x11_helpers() {
        let tools = linux_clipboard_tools(false, true, false);
        let args = |program: &str| {
            tools
                .iter()
                .find(|tool| tool.program == program)
                .unwrap_or_else(|| panic!("{program} is missing from the chain"))
                .args
        };
        assert_eq!(args("xclip"), ["-selection", "clipboard"]);
        assert_eq!(args("xsel"), ["--clipboard", "--input"]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn clipboard_fallback_chain_uses_pbcopy_on_macos() {
        assert_eq!(
            clipboard_tool_programs(&clipboard_fallback_tools()),
            ["pbcopy"]
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn clipboard_fallback_chain_uses_clip_on_windows() {
        assert_eq!(
            clipboard_tool_programs(&clipboard_fallback_tools()),
            ["clip"]
        );
    }

    #[test]
    fn clipboard_fallback_stops_at_the_first_helper_that_takes_the_text() {
        let tools = [
            ClipboardTool {
                program: "first",
                args: &[],
            },
            ClipboardTool {
                program: "second",
                args: &[],
            },
            ClipboardTool {
                program: "third",
                args: &[],
            },
        ];
        let mut attempts = Vec::new();
        let result = write_clipboard_with_tools(&tools, "payload", |tool, text| {
            attempts.push((tool.program, text.to_owned()));
            if tool.program == "second" {
                Ok(())
            } else {
                Err("no display".to_owned())
            }
        });
        assert_eq!(result, Ok(()));
        assert_eq!(
            attempts,
            [
                ("first", "payload".to_owned()),
                ("second", "payload".to_owned()),
            ],
            "the chain stops once a helper takes the text"
        );
    }

    #[test]
    fn clipboard_fallback_error_names_every_helper_it_tried() {
        let tools = [
            ClipboardTool {
                program: "wl-copy",
                args: &[],
            },
            ClipboardTool {
                program: "xclip",
                args: &["-selection", "clipboard"],
            },
        ];
        let error = write_clipboard_with_tools(&tools, "payload", |tool, data| {
            assert_eq!(data, "payload");
            Err(format!("could not start {}", tool.program))
        })
        .unwrap_err();
        for program in ["wl-copy", "xclip"] {
            assert!(error.contains(program), "{program} is missing from {error}");
        }
        assert!(error.contains("could not start xclip"), "{error}");
    }

    #[test]
    fn clipboard_fallback_without_a_helper_reports_that_none_exists() {
        let error = write_clipboard_with_tools(&[], "payload", |_, _| Ok(())).unwrap_err();
        assert!(error.contains("no local clipboard helper"), "{error}");
    }

    fn temp_keybindings_path(name: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock is after the epoch")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "vanora-tui-hotkeys-{name}-{}-{unique}.json",
            std::process::id()
        ))
    }

    #[test]
    fn hotkeys_render_pi_tables_from_the_current_keymap() {
        let path = temp_keybindings_path("tables");
        std::fs::write(
            &path,
            r#"{"tui.altScreen.search": "f2", "app.tools.expand": "f3"}"#,
        )
        .unwrap();
        let keymap = keymap::Keymap::load(Some(&path));

        let markdown = hotkeys_markdown(&keymap);

        assert!(
            markdown.starts_with("### Keyboard Shortcuts\n\n"),
            "{markdown}"
        );
        for title in ["Navigation", "Editing", "Other"] {
            assert!(
                markdown.contains(&format!("**{title}**\n\n| Key | Action |\n| --- | --- |\n")),
                "the {title} table is missing from:\n{markdown}"
            );
        }
        assert!(
            markdown.contains("| `F2` | Search the transcript |"),
            "{markdown}"
        );
        assert!(
            markdown.contains("| `F3` | Toggle tool call details |"),
            "{markdown}"
        );
        // The override replaced the default instead of adding a row.
        assert!(!markdown.contains("Ctrl+Shift+F"), "{markdown}");
        // Pi's table replaced the old bullet list and its Vanora-only footnotes.
        assert!(!markdown.contains("\n- "), "{markdown}");
        assert!(!markdown.contains("Keybindings file:"), "{markdown}");
        assert!(!markdown.contains("/durable"), "{markdown}");
        assert!(!markdown.contains("tui.select.*"), "{markdown}");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn hotkeys_omit_sections_without_bindings() {
        let path = temp_keybindings_path("empty");
        let overrides = keymap::definitions()
            .iter()
            .map(|definition| format!("\"{}\": []", definition.action))
            .collect::<Vec<_>>()
            .join(",");
        std::fs::write(&path, format!("{{{overrides}}}")).unwrap();
        let keymap = keymap::Keymap::load(Some(&path));

        let markdown = hotkeys_markdown(&keymap);

        assert_eq!(
            markdown, "### Keyboard Shortcuts\n\n",
            "a section without bindings must not render a header-only table"
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn hotkeys_escape_pipes_in_table_cells() {
        assert_eq!(markdown_table_cell("Ctrl+|Split"), "Ctrl+\\|Split");
        assert_eq!(markdown_table_cell("Next model"), "Next model");
    }

    #[test]
    fn tree_keeps_errored_and_aborted_tool_call_only_assistant_entries_visible() {
        let errored = json!({
            "kind": "message",
            "data": {
                "type": "assistant",
                "payload": {
                    "text": "",
                    "stop_reason": "error"
                }
            }
        });
        assert!(!session_tree_entry_is_tool_call_only(&errored));
        let normal = json!({
            "kind": "message",
            "data": {
                "type": "assistant",
                "payload": {
                    "text": "",
                    "stop_reason": "tool_use"
                }
            }
        });
        assert!(session_tree_entry_is_tool_call_only(&normal));
    }
}
