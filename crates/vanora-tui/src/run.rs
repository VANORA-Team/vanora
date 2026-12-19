use super::*;
use crate::slash_commands::{CommandAccess, CommandContext, PromptSubmission, SubmissionOutcome};
use vanora_tui_sdk::terminal_io::{KeyboardSupport, TerminalIo};

struct SignalListener(JoinHandle<()>);

impl Drop for SignalListener {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct StartupTerminal {
    terminal_events: TerminalEvents,
    terminal: TerminalRuntime,
    termination_listener: SignalListener,
    session: TerminalSession<ProgramStatusReporter>,
}

impl StartupTerminal {
    fn enter(options: TerminalOptions, keyboard: KeyboardSupport) -> Result<Self> {
        let signal = TerminationSignal::new()?;
        let session = TerminalSession::enter_with_keyboard_support(
            options,
            ProgramStatusReporter::from_env(),
            keyboard,
        )?;
        let io = session.terminal_io();
        let terminal = TerminalRuntime::new(&io)?;
        let terminal_events = TerminalEvents::new(terminal_colors::take_pending_input());
        let termination_listener = SignalListener(tokio::spawn(async move {
            let exit_code = signal.wait().await.unwrap_or(1);
            io.restore();
            log::logger().flush();
            // The event loop can be waiting on a non-cancellable operation.
            std::process::exit(exit_code);
        }));
        Ok(Self {
            terminal_events,
            terminal,
            termination_listener,
            session,
        })
    }
}

struct StartupDraft {
    options: TerminalOptions,
    keyboard: KeyboardSupport,
    preview: Option<(StartupTerminal, App)>,
}

impl StartupDraft {
    fn new(options: TerminalOptions, keyboard: KeyboardSupport) -> Self {
        Self {
            options,
            keyboard,
            preview: None,
        }
    }

    async fn wait_for_models<T>(
        &mut self,
        lookup: impl Future<Output = Result<T>>,
        interactive: bool,
        prompt: &str,
        keymap: &keymap::KeymapCell,
    ) -> Result<Option<T>> {
        if !interactive {
            return lookup.await.map(Some);
        }
        tokio::pin!(lookup);
        // Avoid flashing a loading frame when model discovery finishes immediately.
        tokio::select! {
            biased;
            result = &mut lookup => return result.map(Some),
            () = time::sleep(Duration::from_millis(50)) => {}
        }
        let mut terminal = StartupTerminal::enter(self.options, self.keyboard)?;
        let io = terminal.session.terminal_io();
        let mut app = App::new("", None, "", prompt.to_owned(), None);
        app.keymap = keymap.clone();
        app.status = "Loading models…".to_owned();
        let images = ImageProtocol::detect();
        let mut size = terminal::size().context("read terminal size")?;
        let result = loop {
            terminal.terminal.draw(
                &io,
                size,
                |_| Vec::new(),
                |frame| {
                    let rows = draw(&app, &[], 0, frame, images);
                    set_main_screen_caret(frame, self.options, &rows);
                    rows
                },
                |rows| park_cursor(rows.caret),
            )?;
            tokio::select! {
                biased;
                result = &mut lookup => break result,
                wake = terminal.terminal_events.notified() => {
                    if wake.is_none() {
                        break lookup.await;
                    }
                    if terminal.terminal_events.drain()?.into_iter().any(|event| {
                        Self::handle_event(&mut app, &io, &mut size, event)
                    }) {
                        return Ok(None);
                    }
                }
            }
        }?;
        self.preview = Some((terminal, app));
        Ok(Some(result))
    }

    fn set_status(&mut self, status: &str) -> Result<()> {
        let Some((terminal, app)) = &mut self.preview else {
            return Ok(());
        };
        app.status = status.to_owned();
        let io = terminal.session.terminal_io();
        let size = terminal::size().context("read terminal size")?;
        let images = ImageProtocol::detect();
        terminal.terminal.draw(
            &io,
            size,
            |_| Vec::new(),
            |frame| {
                let rows = draw(app, &[], 0, frame, images);
                set_main_screen_caret(frame, self.options, &rows);
                rows
            },
            |rows| park_cursor(rows.caret),
        )?;
        Ok(())
    }

    fn handle_event(
        app: &mut App,
        io: &TerminalIo<ProgramStatusReporter>,
        size: &mut (u16, u16),
        event: Event,
    ) -> bool {
        match event {
            Event::FocusGained => io.set_terminal_focused(true),
            Event::FocusLost => io.set_terminal_focused(false),
            Event::Resize(width, height) => *size = (width, height),
            Event::Paste(text) => app.insert_prompt_paste(&text),
            Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                let keymap = app.keymap.current();
                if keymap.matches(&key, keymap::INPUT_SUBMIT)
                    || keymap.matches(&key, keymap::MESSAGE_FOLLOW_UP)
                {
                    app.status = "Loading models… Submit when the session is ready.".to_owned();
                    return false;
                }
                let width = prompt_input_width(app, editor_width(app, size.0, size.1));
                return matches!(
                    input::handle_key(app, key, width),
                    Action::Quit | Action::CloseTab
                );
            }
            _ => {}
        }
        false
    }

    fn apply_draft(&mut self, target: &mut App, prompt: String) -> Result<bool> {
        let Some((terminal, draft)) = &mut self.preview else {
            target.set_prompt(prompt);
            return Ok(true);
        };
        let io = terminal.session.terminal_io();
        let mut size = terminal::size().context("read terminal size")?;
        // Route input already buffered during startup to the draft at the handoff.
        loop {
            let events = terminal.terminal_events.drain()?;
            if events.is_empty() {
                break;
            }
            if events
                .into_iter()
                .any(|event| Self::handle_event(draft, &io, &mut size, event))
            {
                return Ok(false);
            }
        }
        target.set_prompt(std::mem::take(&mut draft.prompt));
        target.cursor = draft.cursor;
        target.prompt_pastes = std::mem::take(&mut draft.prompt_pastes);
        target.prompt_paste_counter = draft.prompt_paste_counter;
        target.prompt_vertical_column = draft.prompt_vertical_column;
        target.prompt_undo = std::mem::take(&mut draft.prompt_undo);
        target.prompt_redo = std::mem::take(&mut draft.prompt_redo);
        target.prompt_kill_ring = std::mem::take(&mut draft.prompt_kill_ring);
        target.last_prompt_edit_was_word = draft.last_prompt_edit_was_word;
        target.last_prompt_action = draft.last_prompt_action;
        target.prompt_yank_byte_range = draft.prompt_yank_byte_range.take();
        target.last_ctrl_c = draft.last_ctrl_c;
        Ok(true)
    }

    fn into_terminal(self) -> Result<StartupTerminal> {
        match self.preview {
            Some((terminal, _)) => Ok(terminal),
            None => StartupTerminal::enter(self.options, self.keyboard),
        }
    }
}

fn prompt_path_source(tab: &Tab, hosts: &hosts::Hosts) -> Option<PathAutocompleteSource> {
    match hosts.mode(tab) {
        SessionMode::Local(_) => tab
            .autocomplete_root
            .clone()
            .map(PathAutocompleteSource::Local),
        SessionMode::Remote(remote) if !remote.access.is_view_only() => {
            Some(PathAutocompleteSource::Remote {
                peer: remote.peer.clone(),
                session_id: tab.remote_session_id.clone()?,
            })
        }
        SessionMode::Remote(_) => None,
    }
}

/// The most worker events one loop iteration applies before it reads terminal input
/// again. Codex applies one event per select; a bounded batch keeps the per-iteration
/// poll work amortized while a burst still cannot hold a key back for longer than the
/// batch takes to apply.
pub(crate) const WORKER_EVENT_BATCH: usize = 64;

/// Applies up to [`WORKER_EVENT_BATCH`] queued worker events, oldest first, and reports
/// whether more are still waiting.
pub(crate) fn drain_worker_events(
    deferred: &mut VecDeque<(usize, UiEvent)>,
    event_rx: &mut mpsc::UnboundedReceiver<(usize, UiEvent)>,
    mut apply: impl FnMut(usize, UiEvent),
) -> bool {
    let mut applied = 0;
    while applied < WORKER_EVENT_BATCH {
        let Some((tab_id, event)) = deferred.pop_front().or_else(|| event_rx.try_recv().ok())
        else {
            return false;
        };
        apply(tab_id, event);
        applied += 1;
    }
    !deferred.is_empty() || !event_rx.is_empty()
}

/// Hands a prompt to the session. A local session takes it on the same ordered channel as
/// the settings, so a setting submitted earlier is applied before the prompt starts a turn;
/// a remote tab sends it on its own channel, which is already ordered by request id.
pub(crate) fn send_prompt(tab: &Tab, remote: bool, prompt: TuiPrompt) -> bool {
    if remote {
        return tab
            .prompt_tx
            .as_ref()
            .is_some_and(|tx| tx.send(prompt).is_ok());
    }
    tab.setting_tx
        .send(SessionSettingRequest::Prompt(prompt))
        .is_ok()
}

/// Start a prompt while leaving the editor draft and attachments alone. Callers that
/// submit the draft clear it after the session accepted the prompt.
pub(crate) fn start_prompt(
    tab: &mut Tab,
    remote: bool,
    prompt: &str,
    images: Vec<RawImageContent>,
) -> bool {
    let image_count = images.len();
    if !send_prompt(
        tab,
        remote,
        TuiPrompt {
            text: prompt.to_owned(),
            images,
        },
    ) {
        tab.app.state = RunState::Unavailable;
        tab.app.status = "Session unavailable · press Esc or q to close".to_owned();
        return false;
    }
    tab.app.notification_prompt = Some(prompt.to_owned());
    tab.app.notification_assistant_text = None;
    tab.app.uncertain_queue_drafts.clear();
    if remote {
        tab.app.pending_remote_prompt = Some(PendingRemotePrompt {
            text: prompt.to_owned(),
            image_count,
        });
    }
    let attached = if image_count == 0 {
        String::new()
    } else {
        format!(" [{image_count} image(s) attached]")
    };
    // Multi-user rooms render the server's broadcast in authoritative order.
    if tab.app.is_multi_user() {
        tab.app.painted_submitted_prompt = false;
        tab.app.painted_submitted_prompt_text = None;
    } else {
        append_submitted_prompt(&mut tab.app.transcript, prompt, &attached);
        tab.app.painted_submitted_prompt = true;
        tab.app.painted_submitted_prompt_text = Some(prompt.to_owned());
    }
    if !prompt.is_empty() && tab.app.session_name.is_none() && tab.title.starts_with("Session ") {
        tab.set_session_title(prompt);
    }
    tab.app.state = RunState::Running;
    tab.app.status = if image_count == 0 {
        "Starting agent…".to_owned()
    } else {
        format!("Starting agent · sending {image_count} image(s)…")
    };
    tab.app.follow_output();
    true
}

/// Send a subagent request from the tab. A local session's runs, workflow cells and team answer
/// at once through the tab's handle on them, even while the session runs a turn; a remote tab
/// asks its Core, which answers these right away as well.
pub(crate) fn send_subagent_request(tab: &mut Tab, request: SessionSettingRequest) {
    if let Some(control) = tab.app.subagent_control.clone() {
        match request {
            SessionSettingRequest::SubagentHistory {
                task_id,
                step,
                after,
            } => {
                let result =
                    crate::workers::local_subagent_history(&control, &task_id, step, after);
                tab.app.apply_agent_history(task_id, step, result);
                return;
            }
            SessionSettingRequest::Workflows => {
                tab.app.apply_workflow_runs(control.workflow_runs());
                return;
            }
            SessionSettingRequest::Processes => {
                tab.app
                    .apply_background_processes(control.background_processes());
                return;
            }
            SessionSettingRequest::Team => {
                match control.team_snapshot() {
                    Ok(team) => tab.app.apply_team_snapshot(team),
                    Err(error) => {
                        tab.app.status = sanitize_terminal_text(&format!(
                            "The team could not be read: {error:#}"
                        ));
                    }
                }
                return;
            }
            SessionSettingRequest::TeamHistory { session, known } => {
                let result = control
                    .team_history(&session, known)
                    .map_err(|error| format!("{error:#}"));
                tab.app.apply_team_history(session, result);
                return;
            }
            SessionSettingRequest::TeamJoin { team } => {
                if let Err(error) = control.join_team(team.as_deref()) {
                    tab.app.status =
                        sanitize_terminal_text(&format!("Could not join a team: {error:#}"));
                }
                if let Ok(team) = control.team_snapshot() {
                    tab.app.apply_team_snapshot(team);
                }
                return;
            }
            SessionSettingRequest::TeamLeave => {
                let _ = control.leave_team();
                if let Ok(team) = control.team_snapshot() {
                    tab.app.apply_team_snapshot(team);
                }
                return;
            }
            request @ (SessionSettingRequest::SubagentMessage { .. }
            | SessionSettingRequest::StopSubagent { .. }
            | SessionSettingRequest::StopWorkflow { .. }) => {
                let refresh_workflows =
                    matches!(request, SessionSettingRequest::StopWorkflow { .. });
                if let Some(status) = crate::workers::local_subagent_request(&control, request) {
                    tab.app.status = status;
                }
                if refresh_workflows {
                    tab.app.apply_workflow_runs(control.workflow_runs());
                }
                return;
            }
            request => {
                if tab.setting_tx.send(request).is_err() {
                    tab.app.status = "Session unavailable · the request was not sent".to_owned();
                }
                return;
            }
        }
    }
    if tab.setting_tx.send(request).is_err() {
        tab.app.status = "Session unavailable · the request was not sent".to_owned();
    }
}

/// Refresh background shell status for the working row and tool cards, the agent or team
/// history shown on the open page, the workflow cells while one runs or when the agent
/// started one; and the team sessions when the sidebar asked for them. A local session answers
/// at once, so a long history arrives in a few reads here. Returns whether there is something new
/// to show.
pub(crate) fn sync_agent_requests(tab: &mut Tab) -> bool {
    let now = Instant::now();
    let read = |app: &App| {
        let agent = app
            .viewed_agent_history()
            .map(|history| (history.revision, history.loaded, history.error.is_some()));
        let team = match &app.agent_view {
            Some(crate::AgentKey::Team(id)) => app.team_histories.get(id).map(|read| {
                (
                    read.history.revision,
                    read.history.loaded,
                    read.history.error.is_some(),
                )
            }),
            _ => None,
        };
        (
            agent,
            team,
            app.workflow_runs.len(),
            app.background_processes.len(),
            app.team_sessions.len(),
        )
    };
    let before = read(&tab.app);
    let local = tab.app.subagent_control.is_some();
    for _ in 0..8 {
        let Some(request) = tab.app.agent_history_request(now) else {
            break;
        };
        send_subagent_request(tab, request);
        if !local {
            break;
        }
    }
    if let Some(request) = tab.app.team_history_request(now) {
        send_subagent_request(tab, request);
    }
    let mut workflows_moved = false;
    if tab.app.workflows_due(now) {
        // A local read lands at once; a running workflow's phase and time move with every one.
        let runs_before = local.then(|| tab.app.workflow_runs.clone());
        send_subagent_request(tab, SessionSettingRequest::Workflows);
        workflows_moved = runs_before.is_some_and(|before| {
            before.len() != tab.app.workflow_runs.len()
                || before.iter().zip(&tab.app.workflow_runs).any(|(old, new)| {
                    old.queued != new.queued
                        || old.running != new.running
                        || old.failed != new.failed
                        || old.cancelled != new.cancelled
                        || old.output.len() != new.output.len()
                        || old.elapsed_ms / 1_000 != new.elapsed_ms / 1_000
                })
        });
    }
    let mut processes_moved = false;
    if tab.app.processes_due(now) {
        let processes_before = local.then(|| tab.app.background_processes.clone());
        let now_ms = crate::widgets::agents::now_ms();
        send_subagent_request(tab, SessionSettingRequest::Processes);
        processes_moved = processes_before.is_some_and(|before| {
            before.len() != tab.app.background_processes.len()
                || before
                    .iter()
                    .zip(&tab.app.background_processes)
                    .any(|(old, new)| {
                        old.status != new.status
                            || old.exit_code != new.exit_code
                            || old.timed_out != new.timed_out
                            || old.output_preview.len() != new.output_preview.len()
                            || old.elapsed_ms(now_ms) / 1_000 != new.elapsed_ms(now_ms) / 1_000
                    })
        });
    }
    if tab.app.team_due(now) {
        send_subagent_request(tab, SessionSettingRequest::Team);
    }
    workflows_moved || processes_moved || read(&tab.app) != before
}

/// Regular mode uses the offscreen frame cursor to position the input method. Setting
/// this on the fullscreen backend would make the terminal's hardware cursor visible.
fn set_main_screen_caret(frame: &mut Frame, options: TerminalOptions, rows: &DrawnRows) {
    if options.mode == vanora_tui_sdk::ScreenMode::Regular
        && let Some(caret) = rows.caret
    {
        frame.set_cursor_position(caret);
    }
}

/// The bytes that move the terminal's hidden cursor onto the editor's caret before the frame ends.
///
/// The full-screen UI hides the hardware cursor and paints its own block cursor, but an input
/// method still opens its composition window at the hardware cursor, which a frame leaves after the
/// last cell it changed. On a frame where only the animated mascot moved, that is the mascot, so
/// the composition jumped up to it. Parking the cursor on the caret inside each frame keeps the
/// composition at the text being typed, whatever else the frame repainted. The cursor stays hidden;
/// only its position moves. A frame with no caret leaves it alone.
pub(crate) fn park_cursor(caret: Option<(u16, u16)>) -> Vec<u8> {
    caret.map_or_else(Vec::new, |(column, row)| {
        format!("\x1b[{};{}H", u32::from(row) + 1, u32::from(column) + 1).into_bytes()
    })
}

/// Appends the prompt a user submitted to the transcript.
///
/// A `/skill:<name>` command becomes a collapsible skill card showing the name and its arguments;
/// every other prompt stays a normal user message. The session still receives `prompt` unchanged.
pub(crate) fn append_submitted_prompt(transcript: &mut Transcript, prompt: &str, attached: &str) {
    if let Some((name, arguments)) = skill_command_parts(prompt) {
        append_skill_card(transcript, EntryId::new(), name, arguments);
    } else {
        append_user_transcript_message(transcript, &sanitize_terminal_text(prompt), attached);
    }
}

/// Splits pi's `/skill:<name> <arguments>` prompt form into the skill name and its arguments.
///
/// An empty name is not a skill command, so its prompt stays a user message.
fn skill_command_parts(prompt: &str) -> Option<(&str, &str)> {
    let rest = prompt.strip_prefix("/skill:")?;
    let (name, arguments) = rest.split_once(' ').unwrap_or((rest, ""));
    (!name.is_empty()).then_some((name, arguments.trim()))
}

/// Persist one HTTP idle timeout choice and apply it to new HTTP clients.
///
/// A failed save reports the error and leaves the settings row value unchanged.
pub(crate) fn set_http_idle_timeout(app: &mut App, settings_path: &Path, timeout_ms: u64) {
    match vanora_core::runtime::persist_http_idle_timeout_at(settings_path, Some(timeout_ms)) {
        Ok(()) => {
            vanora_core::runtime::configure_http_idle_timeout(timeout_ms);
            app.http_idle_timeout_ms = timeout_ms;
            app.status = format!(
                "HTTP idle timeout: {}",
                format_http_idle_timeout(timeout_ms)
            );
        }
        Err(error) => {
            app.status = format!(
                "HTTP idle timeout: could not save: {}",
                sanitize_terminal_text(&format!("{error:#}"))
            );
        }
    }
}

/// Persist one transport choice and apply it to the local session.
///
/// A failed save reports the error and leaves the settings row value unchanged.
/// Remote tabs persist the choice without applying it to their server-side
/// session, so the row keeps showing the transport the remote session uses.
pub(crate) fn set_preferred_transport(
    app: &mut App,
    settings_path: &Path,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    transport: PreferredTransport,
    local_session: bool,
) {
    match vanora_core::runtime::persist_preferred_transport_at(settings_path, Some(transport)) {
        Ok(()) if local_session => {
            app.preferred_transport = transport;
            let _ = setting_tx.send(SessionSettingRequest::Transport(transport));
            app.status = format!("Transport: {}", transport.as_str());
        }
        Ok(()) => {
            app.status = format!(
                "Transport: {} saved · remote session keeps its server transport",
                transport.as_str()
            );
        }
        Err(error) => {
            app.status = format!(
                "Transport: could not save: {}",
                sanitize_terminal_text(&format!("{error:#}"))
            );
        }
    }
}

/// Persist one install telemetry choice and apply it to the local session.
///
/// A failed save reports the error and leaves the settings row value unchanged.
/// Remote tabs persist the choice without applying it to their server-side
/// session, so the row keeps showing what the remote session sends.
pub(crate) fn set_install_telemetry(
    app: &mut App,
    settings_path: &Path,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    enabled: bool,
    local_session: bool,
) {
    match vanora_core::runtime::persist_install_telemetry_at(settings_path, Some(enabled)) {
        Ok(()) if local_session => {
            app.install_telemetry = enabled;
            let _ = setting_tx.send(SessionSettingRequest::InstallTelemetry(enabled));
            app.status = format!("Install telemetry: {}", bool_value(enabled));
        }
        Ok(()) => {
            app.status = format!(
                "Install telemetry: {} saved · remote session keeps its server telemetry",
                bool_value(enabled)
            );
        }
        Err(error) => {
            app.status = format!(
                "Install telemetry: could not save: {}",
                sanitize_terminal_text(&format!("{error:#}"))
            );
        }
    }
}

fn save_compaction_threshold(
    tabs: &mut [Tab],
    active_tab: usize,
    mode: &mut SessionMode,
    percent: Option<u8>,
) {
    let active = &mut tabs[active_tab];
    let Some(path) = active.app.compaction_threshold_path.clone() else {
        active.app.status = "Compaction settings unavailable for this session".to_owned();
        return;
    };
    if active.app.compaction_trigger_percent == percent {
        active.app.compaction_threshold_draft = None;
        active.app.status = "Settings".to_owned();
        return;
    }
    if let Err(error) =
        preferences::persist_nested_value(&path, &["compaction", "triggerPercent"], json!(percent))
    {
        active.app.status = format!(
            "Could not save compaction threshold · {}",
            sanitize_terminal_text(&format!("{error:#}")),
        );
        return;
    }

    if let SessionMode::Local(local) = mode
        && local.settings.compaction_threshold_path().as_ref() == Some(&path)
    {
        Arc::make_mut(&mut local.settings.settings).compaction_trigger_percent = percent;
    }
    for tab in tabs.iter_mut() {
        if tab.app.compaction_threshold_path.as_ref() == Some(&path)
            && tab
                .setting_tx
                .send(SessionSettingRequest::CompactionTriggerPercent(percent))
                .is_ok()
        {
            tab.app.compaction_trigger_percent = percent;
        }
    }
    let app = &mut tabs[active_tab].app;
    app.compaction_threshold_draft = None;
    app.status = format!(
        "Auto-compact threshold saved · {}",
        compaction_threshold_value(percent),
    );
}

/// Rewrites `--daemon` into the remote path it stands for: the daemon's URL and
/// owner token as `--server` and `--server-token`, with a new session unless the
/// user chose one.
fn attach_to_daemon(args: &mut Args) -> Result<()> {
    if args.server.is_some() || args.server_token.is_some() {
        bail!("--daemon cannot be combined with --server or --server-token");
    }
    if args.provider.is_some()
        || args.model.is_some()
        || args.base_url.is_some()
        || args.google_cloud_project.is_some()
        || args.google_cloud_location.is_some()
        || args.api.is_some()
        || args.thinking.is_some()
        || args.api_key.is_some()
        || args.resume.is_some()
    {
        bail!("local provider and --resume options cannot be combined with --daemon");
    }
    let endpoint = resolve_daemon_endpoint()?;
    args.server = Some(endpoint.url);
    args.server_token = Some(endpoint.token);
    if args.session.is_none() {
        args.new_session = true;
    }
    Ok(())
}

/// Reads the daemon's published endpoint, starting the daemon when the
/// discovery file is missing or names a process that is gone.
fn resolve_daemon_endpoint() -> Result<vanora_core::runtime::daemon::DaemonEndpoint> {
    let path = vanora_core::runtime::daemon::daemon_file_path()?;
    if let Ok(Some(endpoint)) = vanora_core::runtime::daemon::read_daemon_endpoint(&path)
        && vanora_core::runtime::daemon::endpoint_is_live(endpoint.pid)
    {
        return Ok(endpoint);
    }
    // `vanora daemon start` waits for the endpoint and reports its own log on
    // failure, so this needs no second wait loop.
    let executable = env::current_exe().context("locate the vanora executable")?;
    let output = std::process::Command::new(executable)
        .env_remove(vanora_core::runtime::OSC7577_TOKEN_ENV)
        .arg("daemon")
        .arg("start")
        .output()
        .context("start the Vanora daemon")?;
    if !output.status.success() {
        bail!(
            "could not start the Vanora daemon: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    vanora_core::runtime::daemon::read_daemon_endpoint(&path)?
        .filter(|endpoint| vanora_core::runtime::daemon::endpoint_is_live(endpoint.pid))
        .context("the Vanora daemon did not publish its endpoint")
}

type RestoreRemote =
    fn(Option<PathBuf>) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>;

pub(crate) type ImTest =
    fn(
        String,
        String,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send>>;

pub(crate) type ImControl = fn(
    bool,
    Option<PathBuf>,
) -> std::pin::Pin<
    Box<
        dyn std::future::Future<Output = Result<std::collections::BTreeMap<String, String>>> + Send,
    >,
>;

/// Operations provided by the CLI for its managed Core.
pub struct RemoteCallbacks {
    pub im: ImControl,
    pub im_test: ImTest,
    pub start: hosts::StartHost,
    pub restore: RestoreRemote,
    pub set_switches: hosts::SetRemoteSwitches,
    pub pairing_admin: LocalPairingAdmin,
    pub owner: fn() -> Result<RemotePeer>,
}

pub async fn run(remote: RemoteCallbacks) -> Result<()> {
    run_with_args(Args::parse(), remote, None).await
}

/// Resume the session of a match picked in the local history browser, with its conversation
/// search open on the query and moved to the match.
pub async fn resume_local_session(
    pick: history_search::HistoryPick,
    tool_dir: PathBuf,
    remote: RemoteCallbacks,
) -> Result<()> {
    let mut args = Args::try_parse_from(["vanora"])?;
    args.resume = Some(pick.session_id);
    args.tool_dir = Some(tool_dir);
    run_with_args(args, remote, Some(pick)).await
}

async fn run_with_args(
    mut args: Args,
    remote: RemoteCallbacks,
    search: Option<history_search::HistoryPick>,
) -> Result<()> {
    let RemoteCallbacks {
        im: im_control,
        im_test,
        start: start_host,
        restore,
        set_switches: set_remote_switches,
        pairing_admin: local_pairing_admin,
        owner,
    } = remote;
    let _clipboard_owner = SystemClipboard::acquire();
    if let Some(agent_dir) = args.agent_dir.clone() {
        vanora_core::runtime::set_agent_dir_override(Some(agent_dir));
    }
    vanora_core::runtime::storage::migration::migrate_if_needed(&user_config_dir()?)?;
    if let Err(error) = restore(args.tool_dir.clone()).await {
        eprintln!("vanora: could not restore Remote access: {error:#}");
    }
    let im_path = vanora_core::im::ImConfig::default_path();
    if vanora_core::im::setup::inspect(&im_path)
        .channels
        .iter()
        .any(|channel| channel.managed && channel.enabled)
        && let Err(error) = im_control(true, args.tool_dir.clone()).await
    {
        eprintln!("vanora: could not restore IM accounts: {error:#}");
    }
    if args.daemon {
        attach_to_daemon(&mut args)?;
    }
    let keyboard_support = theme::initialize_for_terminal(args.use_theme.as_deref())?;
    preferences::initialize(theme::settings_path());
    // The first markdown render asks whether links can be hyperlinks, which inside tmux waits up
    // to a second for `tmux display-message`, and the first mermaid fence needs the diagram
    // engine's bundle evaluated. Both start now, off the thread that paints frames.
    let _ = std::thread::Builder::new()
        .name("vanora-hyperlink-probe".to_owned())
        .spawn(|| {
            let _ = terminal_supports_hyperlinks();
        });
    if preferences::markdown_mermaid() != preferences::MarkdownMermaidMode::Off {
        widgets::markdown::warm_mermaid_renderer();
    }
    // `tuiMode` is read once: switching it repaints the whole screen model, so the
    // settings picker only persists the value and asks for a restart.
    let tui_mode = preferences::current().tui_mode;
    let prompt = args.prompt.join(" ");
    let keybindings_path = args.keybindings.clone().or_else(|| {
        user_config_dir()
            .ok()
            .map(|directory| directory.join("keybindings.json"))
    });
    let keymap = keymap::KeymapCell::new(keybindings_path);
    for warning in keymap.current().diagnostics() {
        eprintln!("vanora-tui: warning: {warning}");
    }
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<(usize, UiEvent)>();
    let host_profiles = match hosts::load_profiles() {
        Ok(profiles) => profiles,
        Err(error) if args.host.is_some() => return Err(error),
        Err(error) => {
            eprintln!("vanora-tui: could not load host profiles · {error:#}");
            hosts::HostProfiles::default()
        }
    };
    let explicit_project_trust = args.trust_project;
    let interactive = io::stdout().is_terminal() && io::stdin().is_terminal();
    let terminal_options = TerminalOptions {
        mode: tui_mode.into(),
        show_hardware_cursor: preferences::current().show_hardware_cursor,
        clear_on_shrink: preferences::current().clear_on_shrink,
    };
    let mut startup = StartupDraft::new(terminal_options, keyboard_support);
    let mut startup_warnings = Vec::new();
    let initial_tab_id = 1;
    let (mode, mut initial_tab, resumed_transcript, resumed_prompts) = if args.server.is_some()
        || args.host.is_some()
    {
        if args.provider.is_some()
            || args.model.is_some()
            || args.base_url.is_some()
            || args.google_cloud_project.is_some()
            || args.google_cloud_location.is_some()
            || args.api.is_some()
            || args.thinking.is_some()
            || args.api_key.is_some()
            || args.resume.is_some()
        {
            bail!("local provider and --resume options cannot be combined with --server or --host");
        }
        let mut peer = if args.daemon {
            owner()?
        } else if let Some(name) = args.host.as_deref() {
            host_profiles
                .get(name)
                .with_context(|| format!("unknown host {name:?} in the host profiles"))?
                .peer(name)?
        } else {
            let token = args
                .server_token
                .clone()
                .or_else(|| env::var("VANORA_SERVER_TOKEN").ok())
                .context("provide --server-token or set VANORA_SERVER_TOKEN")?;
            RemotePeer::new(
                args.server
                    .as_deref()
                    .context("missing remote server URL")?,
                token,
            )?
        };
        if let Some(participant_name) = args.participant_name.as_deref() {
            peer = peer.with_participant_name(participant_name)?;
        }
        let remote =
            RemoteSessionMode::connect(peer, args.host.as_deref().map(Arc::from), keymap).await?;
        if remote.access.is_view_only() && !prompt.trim().is_empty() {
            bail!("view-only session grants cannot submit a startup prompt");
        }
        let workspace = if args.remote_workspace.is_some()
            || (args.host.is_some()
                && args.session.is_none()
                && remote.access.session_id().is_none())
        {
            match remote
                .peer
                .host_workspace(args.remote_workspace.as_deref())
                .await
            {
                Ok(workspace) => {
                    if !remote_access::review_startup_workspace(
                        &remote.peer,
                        args.host.as_deref(),
                        vanora_core::protocol::workspace::WorkspaceTrustStatus {
                            path: workspace.path.clone(),
                            trusted: workspace.trusted,
                        },
                        keyboard_support,
                    )
                    .await?
                    {
                        return Ok(());
                    }
                    Some(workspace.path)
                }
                Err(error)
                    if args.remote_workspace.is_none()
                        && error
                            .downcast_ref::<vanora_core::remote::RemoteServerHttpError>()
                            .is_some_and(|error| error.status() == 404) =>
                {
                    None
                }
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        let session_id = choose_remote_session(
            &remote.peer,
            &remote.access,
            args.session.as_deref(),
            args.new_session,
            workspace.as_deref(),
        )
        .await?;
        if workspace.is_none()
            && let Some(workspace) = remote.workspace_for_session(&session_id).await?
            && !remote_access::review_startup_workspace(
                &remote.peer,
                args.host.as_deref(),
                workspace,
                keyboard_support,
            )
            .await?
        {
            return Ok(());
        }
        let tab = remote
            .open_tab(initial_tab_id, &session_id, event_tx.clone())
            .await?;
        (SessionMode::Remote(Box::new(remote)), tab, None, Vec::new())
    } else {
        if args.server_token.is_some() || args.new_session || args.remote_workspace.is_some() {
            bail!("--server-token, --new-session, and --workspace require --server or --host");
        }
        if let Some(raw_session) = args.session.take() {
            if args.resume.is_some() {
                bail!("--session cannot be combined with --resume");
            }
            let session_id = raw_session
                .trim()
                .parse::<vanora_core::runtime::SessionId>()
                .with_context(|| {
                    format!("invalid local --session ID {raw_session:?}; pass a session UUID")
                })?;
            args.resume = Some(session_id);
        }
        let explicit_tool_dir = args.tool_dir_is_explicit();
        let mut tool_dir = args.tool_dir();
        let user_config_dir = user_config_dir()?;
        let workspace_trust =
            vanora_core::runtime::workspace_trust::WorkspaceTrustStore::new(&user_config_dir);
        let mut trust = workspace_trust.status(&tool_dir)?;
        let mut vanora_settings = if trust.allows_project_resources() {
            VanoraSettings::load(&trust.workspace, &user_config_dir)
        } else {
            VanoraSettings::load_user(&user_config_dir)
        };
        let mut store = vanora_settings
            .session_store()
            .context("locate the session store")?;
        // A resumed model belongs to the restored tab. Only launch options constrain new tabs.
        let explicit_model = args.model.is_some();
        let explicit_provider = args.provider.is_some() || env::var_os("VANORA_PROVIDER").is_some();
        let mut resumed_snapshot = None;
        if let Some(id) = args.resume {
            // One read serves the working directory, the model selection, and the transcript the
            // tab starts from, instead of parsing the same session three times.
            let mut snapshot = store.load(id);
            if matches!(
                snapshot,
                Err(vanora_core::runtime::SessionError::SessionNotFound(_))
            ) && interactive
                && trust.trusted.is_none()
            {
                // A previously configured project store is only visible after workspace review.
                let Some(trusted) = trust_prompt::prompt_workspace(
                    "Local",
                    &trust.workspace.to_string_lossy(),
                    keyboard_support,
                )?
                else {
                    return Ok(());
                };
                trust = workspace_trust.set_reviewed(&trust.workspace, trusted)?;
                if trust.allows_project_resources() {
                    store = VanoraSettings::read_for_workspace(&trust.workspace, &user_config_dir)
                        .session_store()
                        .context("locate the project session store")?;
                    snapshot = store.load(id);
                }
            }
            let snapshot = snapshot.with_context(|| format!("load session {id}"))?;
            if !explicit_tool_dir
                && let Some(cwd) = vanora_core::runtime::session_working_directory(&snapshot)
            {
                tool_dir = cwd;
                args.tool_dir = Some(tool_dir.clone());
                trust = workspace_trust.status(&tool_dir)?;
            }
            restore_session_model_selection(&mut args, &snapshot)?;
            resumed_snapshot = Some((id, snapshot));
        }
        if interactive && trust.trusted.is_none() {
            let Some(trusted) = trust_prompt::prompt_workspace(
                "Local",
                &trust.workspace.to_string_lossy(),
                keyboard_support,
            )?
            else {
                return Ok(());
            };
            trust = workspace_trust.set_reviewed(&trust.workspace, trusted)?;
        }
        let workspace_trusted = trust.allows_project_resources();
        tool_dir = trust.workspace;
        args.tool_dir = Some(tool_dir.clone());
        vanora_settings = if workspace_trusted {
            VanoraSettings::load(&tool_dir, &user_config_dir)
        } else {
            VanoraSettings::load_user(&user_config_dir)
        };
        let store = if resumed_snapshot.is_some() {
            store
        } else {
            vanora_settings
                .session_store()
                .context("locate the session store")?
        };
        // Resolve project plugin trust before any tab loads plugins. This runs
        // while the terminal is still on the normal screen, so an Ask prompt
        // can use plain stdout and temporary raw mode.
        match project_trust_decision(
            preferences::current().default_project_trust,
            interactive,
            args.trust_project,
            args.no_plugins || !workspace_trusted,
        ) {
            ProjectTrustDecision::Trust => args.trust_project = true,
            ProjectTrustDecision::Skip => {}
            ProjectTrustDecision::Prompt => {
                match trust_prompt::untrusted_project_plugins(
                    &tool_dir,
                    &vanora_settings.trusted_plugins,
                ) {
                    Ok(entries) if entries.is_empty() => {}
                    Ok(entries) => match trust_prompt::prompt(&entries) {
                        Ok(trust_prompt::TrustPromptChoice::Trust) => {
                            if let Err(error) = preferences::merge_trusted_plugins(
                                theme::settings_path().as_path(),
                                &entries,
                            ) {
                                eprintln!(
                                    "vanora-tui: could not save project plugin trust: {error:#}"
                                );
                            }
                            // Record only the hashes the user approved so vanora-core still
                            // verifies every project plugin's uncached hash before loading it.
                            vanora_settings.trusted_plugins.extend(entries);
                        }
                        Ok(trust_prompt::TrustPromptChoice::Skip) => {}
                        Err(error) => {
                            eprintln!("vanora-tui: project plugin trust prompt: {error}");
                        }
                    },
                    Err(error) => {
                        eprintln!("vanora-tui: could not hash project plugins: {error:#}");
                    }
                }
            }
        }
        let provider_name = args
            .provider
            .clone()
            .or_else(|| env::var("VANORA_PROVIDER").ok());
        vanora_core::runtime::restore_cached_model_catalogs();
        let (model_config, model_config_warnings) = ModelConfig::load_default_lenient();
        startup_warnings.extend(model_config_warnings);
        let requested_provider = provider_name
            .as_deref()
            .map(|provider| {
                model_config.provider_kind(provider)?.with_context(|| {
                    format!(
                        "unknown Vanora provider {provider:?}; define it in ~/.vanora/models.json"
                    )
                })
            })
            .transpose()?;
        if requested_provider.is_none()
            && (args.model.is_some()
                || args.api_key.is_some()
                || args.base_url.is_some()
                || args.google_cloud_project.is_some()
                || args.google_cloud_location.is_some())
        {
            bail!(
                "--model, --api-key, and provider-specific endpoint options require --provider or VANORA_PROVIDER"
            );
        }
        let scope_patterns = args
            .models
            .last()
            .map(|patterns| split_model_patterns(patterns))
            .or_else(|| vanora_settings.enabled_models.clone())
            .unwrap_or_default();
        let init = async {
            let mut explicit_scope_records = None;
            let mut signed_out = false;
            let (provider, model, auth, autocomplete_models) = if let Some(model) =
                args.model.as_ref()
            {
                let provider = requested_provider
                    .context("select a provider with --provider or VANORA_PROVIDER")?;
                validate_provider_api(&provider, args.api)?;
                let mut auth = vanora_core::runtime::check_provider_auth(
                    provider.clone(),
                    args.api_key.clone(),
                    args.base_url.as_deref(),
                    true,
                )
                .await?;
                if provider.id() == "vanora"
                    && auth.configured
                    && vanora_core::runtime::configured_chat_models_for_provider(
                        &provider, &auth, args.api,
                    )
                    .is_empty()
                {
                    auth = vanora_core::runtime::resolve_provider_auth(
                        provider.clone(),
                        args.api_key.clone(),
                        args.base_url.as_deref(),
                        true,
                    )
                    .await?;
                }
                if !scope_patterns.is_empty() {
                    explicit_scope_records =
                        Some(vanora_core::runtime::configured_chat_models_for_provider(
                            &provider, &auth, args.api,
                        ));
                }
                let auth =
                    vanora_core::runtime::apply_configured_model_auth(&provider, model, auth)
                        .await?;
                let mut autocomplete_models = model_config.chat_models(provider.id())?;
                if let Some(api) = args.api {
                    autocomplete_models.retain(|candidate| candidate.api == api.as_str());
                }
                (provider, model.clone(), auth, autocomplete_models)
            } else {
                let mut candidates = vanora_core::runtime::configured_chat_models_with_diagnostics(
                    requested_provider.clone(),
                    args.api,
                    args.api_key.clone(),
                    args.base_url.as_deref(),
                    Some(model_config.as_ref()),
                    |warning| startup_warnings.push(warning),
                )
                .await?;
                if requested_provider.is_none()
                    && vanora_settings
                        .default_model
                        .as_deref()
                        .is_some_and(|default| default.starts_with("vanora/"))
                    && !candidates
                        .iter()
                        .any(|candidate| candidate.provider.id() == "vanora")
                    && let Ok(vanora_provider) = "vanora".parse::<ProviderKind>()
                {
                    let vanora_candidates =
                        vanora_core::runtime::configured_chat_models_with_diagnostics(
                            Some(vanora_provider),
                            args.api,
                            None,
                            args.base_url.as_deref(),
                            Some(model_config.as_ref()),
                            |warning| startup_warnings.push(warning),
                        )
                        .await;
                    match vanora_candidates {
                        Ok(extra) => candidates.extend(extra),
                        Err(error) => startup_warnings
                            .push(format!("cannot resolve Vanora API credentials: {error:#}")),
                    }
                }
                let autocomplete_models = candidates
                    .iter()
                    .flat_map(|provider| provider.models.iter().cloned())
                    .collect::<Vec<_>>();
                let selected =
                    vanora_core::runtime::select_host_chat_model(&candidates, &vanora_settings);
                match selected {
                    Some((selected_provider, selected_model)) => {
                        let auth = vanora_core::runtime::apply_configured_model_auth(
                            &selected_provider.provider,
                            &selected_model.id,
                            selected_provider.auth.clone(),
                        )
                        .await?;
                        if args.api.is_some() {
                            validate_provider_api(&selected_provider.provider, args.api)?;
                        }
                        (
                            selected_provider.provider.clone(),
                            selected_model.id.clone(),
                            auth,
                            autocomplete_models,
                        )
                    }
                    // An explicit provider or API is a selection the user made, so finding nothing for
                    // it stays an error instead of a session on some other provider.
                    None if requested_provider.is_some() || args.api.is_some() => {
                        match &requested_provider {
                            Some(requested_provider) => bail!(
                                "no authenticated chat model is available for provider {}; pass --model to select one explicitly",
                                requested_provider.id()
                            ),
                            None => bail!(
                                "no authenticated provider chat model uses the requested API; configure provider auth or pass --provider and --model"
                            ),
                        }
                    }
                    // Nothing is signed in yet: open the TUI anyway so `/login` can fix that.
                    None => {
                        signed_out = true;
                        let (provider, model) =
                            vanora_core::runtime::signed_out_placeholder_model()?;
                        (
                            provider,
                            model,
                            vanora_core::runtime::ResolvedProviderAuth::default(),
                            autocomplete_models,
                        )
                    }
                }
            };
            Ok((
                provider,
                model,
                auth,
                autocomplete_models,
                explicit_scope_records,
                signed_out,
            ))
        };
        let Some((provider, model, auth, autocomplete_models, explicit_scope_records, signed_out)) =
            startup
                .wait_for_models(init, interactive, &prompt, &keymap)
                .await?
        else {
            return Ok(());
        };
        startup.set_status("Starting session…")?;
        let model_record = autocomplete_models
            .iter()
            .find(|record| record.provider == provider.id() && record.id == model)
            .cloned()
            .or_else(|| vanora_core::runtime::model_catalog::find_model(provider.id(), &model));
        let thinking_autocomplete_items = model_record.as_ref().map_or_else(
            || prompt_model_thinking_items(false, None, false),
            |record| {
                prompt_model_thinking_items(
                    record.capabilities.reasoning,
                    record.thinking_level_map.as_ref(),
                    record.supports_persistent(),
                )
            },
        );
        let mut model_autocomplete_items = autocomplete_models
            .iter()
            .map(PromptAutocompleteItem::from)
            .collect::<Vec<_>>();
        let current_model_item = model_record.as_ref().map_or_else(
            || prompt_model_autocomplete_item(provider.id(), &model, None),
            PromptAutocompleteItem::from,
        );
        if !signed_out
            && !model_autocomplete_items
                .iter()
                .any(|candidate| candidate.value == current_model_item.value)
        {
            model_autocomplete_items.push(current_model_item);
        }
        let mut scoped_model_options = autocomplete_models
            .iter()
            .map(ScopedModelOption::from)
            .collect::<Vec<_>>();
        let current_scope_option = ScopedModelOption {
            provider: provider.id().to_owned(),
            model_id: model.clone(),
            label: model_record
                .as_ref()
                .and_then(|model| model.label().map(str::to_owned)),
            name: model_record
                .as_ref()
                .map_or_else(|| model.clone(), |record| record.name.clone()),
        };
        if !signed_out
            && !scoped_model_options
                .iter()
                .any(|option| option.key() == current_scope_option.key())
        {
            scoped_model_options.push(current_scope_option);
        }
        let base_url = args.base_url.clone().or(auth.base_url);
        let api_key = auth.api_key;
        let mut request_options = auth.request_options;
        vanora_settings.apply_provider_retry_options(&mut request_options);
        if provider.is_builtin() {
            // Startup selected from static and cached catalogs; refresh the
            // active built-in provider's remote catalog in the background.
            let catalog_provider = provider.id().to_owned();
            let catalog_key = (!api_key.is_empty()).then(|| api_key.clone());
            let catalog_base = base_url.clone();
            let sink = ModelCatalogRefreshSink {
                tab_id: initial_tab_id,
                event_tx: event_tx.clone(),
            };
            tokio::spawn(async move {
                if let Err(error) =
                    vanora_core::runtime::refresh_provider_model_catalog_with_diagnostics(
                        &catalog_provider,
                        catalog_key.as_deref(),
                        catalog_base.as_deref(),
                        Duration::from_millis(
                            vanora_core::runtime::MODEL_CATALOG_REFRESH_TIMEOUT_MS,
                        ),
                        |warning| sink.report_warning(warning),
                    )
                    .await
                {
                    sink.report_warning(format!(
                        "Model catalog refresh for {catalog_provider} failed: {error:#}"
                    ));
                }
                if matches!(catalog_provider.as_str(), "vanora" | "openai-codex")
                    && let Ok(items) = cached_model_items(&catalog_provider)
                {
                    let _ = sink.event_tx.send((
                        sink.tab_id,
                        UiEvent::ModelSpeedsRefreshed {
                            provider: catalog_provider,
                            items,
                        },
                    ));
                }
            });
        }
        let project_agent_dir = tool_dir.join(".vanora").join("agents");
        let agent_user_dir = user_agent_dir()?;
        let mut plugin_manager = PluginManager::empty();
        if !args.no_plugins {
            let plugin_config = PluginLoadConfig {
                workspace: &tool_dir,
                user_config_dir: &user_config_dir,
                settings: &vanora_settings,
                cli_plugins: &args.plugins,
                workspace_trusted,
                trust_project: args.trust_project,
            };
            for error in load_plugins(&mut plugin_manager, &plugin_config).await {
                startup_warnings.push(format!("plugin: {error}"));
            }
        }
        let plugin_manager = Arc::new(plugin_manager);
        let mut settings_prompt_paths = vanora_settings.prompt_paths();
        let mut settings_skill_paths = vanora_settings.skill_paths();
        settings_prompt_paths.extend(
            plugin_manager
                .prompt_paths()
                .into_iter()
                .map(|(_, path)| path),
        );
        settings_skill_paths.extend(
            plugin_manager
                .skill_roots()
                .into_iter()
                .map(|(_, path)| path),
        );
        let (prompt_templates, skills) =
            vanora_core::runtime::workspace_resources::discover_workspace_catalogs_with_trust(
                workspace_trusted.then_some(tool_dir.as_path()),
                agent_user_dir.parent(),
                true,
                true,
                &settings_prompt_paths,
                &settings_skill_paths,
            );
        let scoped_models = if scope_patterns.is_empty() {
            Vec::new()
        } else {
            let scope_records = explicit_scope_records
                .as_deref()
                .unwrap_or(&autocomplete_models);
            let resolved =
                vanora_core::runtime::resolve_model_scope(&scope_patterns, scope_records);
            for diagnostic in &resolved.diagnostics {
                startup_warnings.push(diagnostic.message.clone());
            }
            resolved.models
        };
        let mcp = load_local_mcp_config(&tool_dir, workspace_trusted, &plugin_manager)?;
        let settings = SessionSettings {
            provider: provider.clone(),
            api: args.api,
            model: model.clone(),
            api_key,
            api_key_override: args.api_key.clone(),
            base_url_override: args.base_url.clone(),
            request_options: request_options.clone(),
            thinking_selection: args
                .thinking
                .map(ThinkingArg::selection)
                .unwrap_or(ThinkingSelection::Unspecified),
            base_url,
            google_cloud_project: args
                .google_cloud_project
                .clone()
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    request_options
                        .env
                        .as_ref()
                        .and_then(|values| values.get("GOOGLE_CLOUD_PROJECT"))
                        .cloned()
                        .filter(|value| !value.is_empty())
                })
                .or_else(|| {
                    request_options
                        .env
                        .as_ref()
                        .and_then(|values| values.get("GCLOUD_PROJECT"))
                        .cloned()
                        .filter(|value| !value.is_empty())
                })
                .or_else(|| {
                    env::var("GOOGLE_CLOUD_PROJECT")
                        .ok()
                        .filter(|value| !value.is_empty())
                })
                .or_else(|| {
                    env::var("GCLOUD_PROJECT")
                        .ok()
                        .filter(|value| !value.is_empty())
                }),
            google_cloud_location: args
                .google_cloud_location
                .clone()
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    request_options
                        .env
                        .as_ref()
                        .and_then(|values| values.get("GOOGLE_CLOUD_LOCATION"))
                        .cloned()
                        .filter(|value| !value.is_empty())
                })
                .or_else(|| {
                    env::var("GOOGLE_CLOUD_LOCATION")
                        .ok()
                        .filter(|value| !value.is_empty())
                }),
            tool_dir: tool_dir.clone(),
            workspace_trusted,
            plugins: plugin_manager,
            agent_user_dir,
            agent_project_dir: project_agent_dir,
            settings_skill_paths,
            settings_prompt_paths,
            store: store.clone(),
            permission_mode: args.permission_mode,
            permission_preset: args
                .permission_preset
                .as_deref()
                .map(str::parse)
                .transpose()
                .map_err(|error| anyhow::anyhow!("{error}"))?,
            sandbox_mode: args
                .sandbox_mode
                .as_deref()
                .map(str::parse)
                .transpose()
                .map_err(|error| anyhow::anyhow!("{error}"))?,
            approval_policy: args.approval_policy,
            auto_review: args.auto_review.then_some(true),
            mcp,
            prompt_templates,
            skills,
            scoped_models,
            task_completion_notification_mode: vanora_settings.task_completion_notification_mode,
            settings: Arc::new(vanora_settings.clone()),
        };
        let display_api = args
            .api
            .or_else(|| model_record.as_ref()?.api.parse::<ProviderApi>().ok())
            .or_else(|| provider.chat_apis().first().copied());
        let (mut session, resumed_transcript, resumed_prompts) = match args.resume {
            Some(id) => {
                let config = settings.run_config();
                let session = AgentSession::resume_with_tool_dir(config, store.clone(), id)?;
                // A session picked from the history search lands on the picked match's entry.
                let anchor = search
                    .as_ref()
                    .filter(|pick| pick.session_id == id)
                    .map(|pick| pick.entry_id);
                let (transcript, prompts) = match &resumed_snapshot {
                    Some((snapshot_id, snapshot)) if *snapshot_id == id => (
                        transcript_from_entries(snapshot.active_branch()?, anchor),
                        user_prompts_from_snapshot(snapshot)?,
                    ),
                    _ => {
                        let snapshot = store.load(id)?;
                        (
                            transcript_from_entries(snapshot.active_branch()?, anchor),
                            user_prompts_from_snapshot(&snapshot)?,
                        )
                    }
                };
                (session, Some(transcript), prompts)
            }
            None => (
                settings.create_session(settings.run_config())?,
                None,
                Vec::new(),
            ),
        };
        session.set_plugins(Arc::clone(&settings.plugins));
        let tab = Tab::new(NewTabParams {
            id: initial_tab_id,
            session,
            settings: settings.clone(),
            provider: provider.clone(),
            api: display_api,
            model: model.clone(),
            model_autocomplete_items: model_autocomplete_items.clone(),
            thinking_autocomplete_items: thinking_autocomplete_items.clone(),
            scoped_model_options: scoped_model_options.clone(),
            keymap: keymap.clone(),
            event_tx: event_tx.clone(),
        });
        (
            SessionMode::Local(Box::new(LocalSessionMode {
                settings,
                provider,
                api: display_api,
                model,
                model_autocomplete_items,
                thinking_autocomplete_items,
                scoped_model_options,
                keymap,
                signed_out,
                explicit_provider,
                explicit_model,
                cli_plugins: (!args.no_plugins).then(|| args.plugins.clone()),
                closing_sessions: Arc::default(),
                pending_sessions: Arc::default(),
            })),
            tab,
            resumed_transcript,
            resumed_prompts,
        )
    };
    let tui_plugin_workspace = args.tool_dir();
    let tui_plugin_config_dir = if args.no_plugins {
        None
    } else {
        user_config_dir().ok()
    };
    let load_tui_plugins = || {
        let trust_project = project_trust_decision(
            preferences::current().default_project_trust,
            interactive,
            explicit_project_trust,
            args.no_plugins,
        ) == ProjectTrustDecision::Trust;
        tui_plugin_config_dir.as_ref().map_or_else(
            || (Arc::new(tui_plugins::Catalog::default()), Vec::new()),
            |config_dir| {
                tui_plugins::Catalog::load(
                    &tui_plugin_workspace,
                    config_dir,
                    &args.plugins,
                    vanora_core::runtime::workspace_trust::WorkspaceTrustStore::new(config_dir)
                        .status(&tui_plugin_workspace)
                        .is_ok_and(|status| status.allows_project_resources()),
                    trust_project,
                )
            },
        )
    };
    let (mut tui_plugin_catalog, plugin_diagnostics) = load_tui_plugins();
    startup_warnings.extend(plugin_diagnostics.iter().cloned());
    let showed_startup_draft = startup.preview.is_some();
    if !showed_startup_draft {
        for warning in &startup_warnings {
            eprintln!("vanora-tui: {warning}");
        }
    }
    let mut hosts = hosts::Hosts::new(host_profiles, &initial_tab, mode);
    if !startup.apply_draft(&mut initial_tab.app, prompt)? {
        return Ok(());
    }
    let StartupTerminal {
        mut terminal_events,
        mut terminal,
        session,
        termination_listener,
    } = startup.into_terminal()?;
    let terminal_io = session.terminal_io();
    let mut tabs = vec![initial_tab];
    tabs[0].app.host_autocomplete_items = Arc::clone(&hosts.autocomplete);
    if let Some((transcript, anchor_at)) = resumed_transcript {
        tabs[0].app.pending_search_anchor = tabs[0]
            .app
            .transcript
            .merge_history_after_header_at(transcript, anchor_at);
        // A match picked in the history search opens its session with the conversation search on
        // the query, moved to the match once the first frame lays the transcript out.
        if let Some(pick) = search
            .as_ref()
            .filter(|pick| tabs[0].session_id == Some(pick.session_id))
        {
            input::open_transcript_search(&mut tabs[0].app, &pick.query);
        }
    }
    for prompt in resumed_prompts {
        tabs[0].app.add_prompt_history(&prompt);
    }
    if showed_startup_draft {
        // Writing to stderr would move the cursor underneath the frame renderer.
        for warning in startup_warnings {
            tabs[0].app.transcript.push_str(&format!(
                "\n[startup warning] {}\n",
                sanitize_single_line(&warning),
            ));
        }
    }
    if let Some(warning) = plugin_diagnostics.first() {
        let app = &mut tabs[0].app;
        app.status = sanitize_terminal_text(&plugin_diagnostics.join("\n"));
        app.set_flash(sanitize_single_line(warning), Duration::from_secs(8));
    }
    let mut active_tab = 0usize;
    let mut clipboard_tab_id = initial_tab_id;
    let mut next_tab_id = initial_tab_id + 1;
    let mut next_agent_setting_sync_id = 1_u64;
    let mut deferred_events = VecDeque::new();
    let mut clock = FrameClock::new();
    let mut dirty = true;
    let mut last_rows = DrawnRows::default();
    // The scroll offsets of the last iteration, so a scroll from any source keeps the `Auto`
    // scrollbar on screen for a moment.
    let mut painted_scroll = conversation::PaintedScroll::capture(&tabs[active_tab].app);
    let mut seen_generation = terminal_io.generation();
    // The environment does not change while the TUI runs, so the protocol is detected once and
    // the same value decides both how a frame is painted and which sequences follow it.
    let image_protocol = ImageProtocol::detect();
    let mut image_painter = ImagePainter::new(image_protocol);
    // Input polling and the spinner share the old 50 ms ticker cadence.
    const TICK: Duration = Duration::from_millis(50);
    /// How long an idle loop sleeps when nothing is animating; terminal input wakes it sooner.
    const IDLE_WAIT: Duration = Duration::from_secs(1);
    let mut last_animation = Instant::now();
    // The loop paints dozens of frames per second, so the terminal size is read once and kept
    // current from the resize events instead of asking the terminal on every iteration.
    let (mut width, mut height) = terminal::size().context("read terminal size")?;
    // A window being dragged to a new size reports every size it passes through, and each width
    // lays the whole transcript out again. The first size of a resize is laid out at once; the
    // sizes that follow it within `RESIZE_SETTLE` keep that layout until the size has stopped
    // changing for that long, and the transcript is then laid out at the size the resize ended on.
    const RESIZE_SETTLE: Duration = Duration::from_millis(120);
    let mut last_resize: Option<Instant> = None;
    let mut resize_hold_until: Option<Instant> = None;
    // A theme edit is a file the user saves while the TUI runs, so the file is checked for a
    // change at this pace rather than on every frame.
    const THEME_CHECK: Duration = Duration::from_secs(1);
    let mut last_theme_check = Instant::now();

    // The batch of terminal events below can end the session (`Action::Quit`, a closed tab), and
    // that has to leave the loop instead of only the batch.
    'session: loop {
        let mut changed = false;
        let more_worker_events =
            drain_worker_events(&mut deferred_events, &mut event_rx, |tab_id, event| {
                sync_clipboard_tab(&mut tabs, active_tab, &mut clipboard_tab_id);
                if let UiEvent::TabResumed { result, .. } = event {
                    place_loaded_resume(
                        &mut tabs,
                        &mut active_tab,
                        &mut next_tab_id,
                        hosts.primary(),
                        &event_tx,
                        tab_id,
                        *result,
                    );
                } else if let UiEvent::HostTask(next) = event {
                    host_tasks::receive(tab_id, *next, &mut tabs, &hosts, &event_tx);
                } else if let UiEvent::RemoteTabReady { result } = event {
                    place_remote_tab(&mut tabs, &mut active_tab, tab_id, *result, &event_tx);
                } else if let UiEvent::HostDirectory(update) = event {
                    hosts.update_directory(tab_id, *update, &mut tabs);
                } else if let UiEvent::HostTabOpened { name, path, result } = event {
                    hosts.finish_open(
                        (name, path),
                        tab_id,
                        *result,
                        &mut tabs,
                        &mut active_tab,
                        &event_tx,
                    );
                } else if let UiEvent::BranchedTabReady { result, .. } = event {
                    place_branched_tab(
                        &mut tabs,
                        &mut active_tab,
                        &mut next_tab_id,
                        hosts.primary(),
                        &event_tx,
                        tab_id,
                        *result,
                    );
                } else if let UiEvent::Interaction(request) = event {
                    let is_background_tab = tabs
                        .get(active_tab)
                        .is_none_or(|active| active.id != tab_id);
                    if matches!(request.kind(), InteractionKind::HostCoordination { .. }) {
                        host_tasks::coordinate(tab_id, request, &mut tabs, &hosts, &event_tx);
                    } else {
                        dispatch_worker_event_with_notification(
                            &mut tabs,
                            tab_id,
                            UiEvent::Interaction(request),
                            is_background_tab || !terminal_io.is_terminal_focused(),
                            &event_tx,
                        );
                    }
                } else {
                    let is_background_tab = tabs
                        .get(active_tab)
                        .is_none_or(|active| active.id != tab_id);
                    dispatch_worker_event_with_notification(
                        &mut tabs,
                        tab_id,
                        event,
                        is_background_tab || !terminal_io.is_terminal_focused(),
                        &event_tx,
                    );
                }
                changed = true;
            });
        for tab in &mut tabs {
            host_tasks::poll(tab, &hosts, &event_tx);
            tui_plugins::bind(tab, &tui_plugin_catalog);
            if !Arc::ptr_eq(&tab.app.host_autocomplete_items, &hosts.autocomplete) {
                tab.app.host_autocomplete_items = Arc::clone(&hosts.autocomplete);
            }
            if tab.app.pending_paste_autocomplete {
                tab.app.pending_paste_autocomplete = false;
                let tab_id = tab.id;
                let path_source = prompt_path_source(tab, &hosts);
                schedule_prompt_autocomplete(&mut tab.app, tab_id, path_source, &event_tx, false);
                // Scheduling can drop the menu and rewrite the prompt row, so a
                // frame with that state has to be painted even though no key or
                // worker event caused it.
                changed = true;
            }
        }
        for tab in &mut tabs {
            let login_open = tab.app.login.is_some() || crate::im_setup::is_animating(&tab.app);
            login::poll(&mut tab.app);
            if tab.app.state == RunState::Editing
                && !tab.app.bash_running
                && !tab.app.has_pending_session_operation()
                && tab.app.current_interaction().is_none()
                && let Some(model) = tab.app.pending_login_model.take()
            {
                select_tui_model(&mut tab.app, &tab.setting_tx, &model, ModelSpeed::Standard);
                changed = true;
            }
            // A model chosen while the agent worked takes over once the run has ended. The editor
            // holds its next prompt while the switch is pending, so that prompt runs on it.
            if tab.app.state == RunState::Editing
                && !tab.app.bash_running
                && !tab.app.has_pending_session_operation()
                && let Some(next) = tab.app.next_run_model.take()
            {
                switch_to_next_run_model(&mut tab.app, &tab.setting_tx, next);
                changed = true;
            }
            // A thinking level chosen while the agent worked follows the model, which it may
            // depend on, once that switch is through.
            if tab.app.state == RunState::Editing
                && !tab.app.bash_running
                && !tab.app.has_pending_session_operation()
                && tab.app.next_run_model.is_none()
                && let Some(selection) = tab.app.next_run_thinking.take()
            {
                let command = format!("/thinking {}", thinking_selection_label(selection));
                send_thinking_selection(&mut tab.app, &tab.setting_tx, selection, &command);
                changed = true;
            }
            crate::tui_plugins::set_im_control(
                &mut tab.app,
                im_control,
                im_test,
                args.tool_dir.clone(),
            );
            if let Some(ui) = tab.app.im_setup.as_mut() {
                ui.controller
                    .get_or_insert_with(|| (im_control, args.tool_dir.clone()));
            }
            if crate::im_setup::poll(&mut tab.app) {
                changed = true;
            }
            if let Some((text, label)) = crate::im_setup::take_copy_request(&mut tab.app) {
                spawn_clipboard_copy(
                    &event_tx,
                    tab.id,
                    text,
                    false,
                    ClipboardCopySource::ImSetup(label),
                );
            }
            // A completed login closes its panel and can add a notice to the transcript.
            if tab.app.flush_transcript_notices() || login_open != tab.app.login.is_some() {
                changed = true;
            }
        }
        let now = Instant::now();
        for tab in &mut tabs {
            if tab.app.refresh_retry_status(now) {
                changed = true;
            }
        }
        let mut unresolved_agent_settings = Vec::new();
        for tab in &mut tabs {
            if tab.worker.as_ref().is_some_and(JoinHandle::is_finished) {
                if tab.app.agent_setting_sync_owner == Some(tab.id)
                    && let (Some(setting), Some(sync_id)) =
                        (tab.app.agent_setting_pending, tab.app.agent_setting_sync_id)
                    && !tab.app.agent_setting_uncertain.contains(&setting)
                {
                    unresolved_agent_settings.push((
                        tab.id,
                        UiEvent::AgentSettingFinished {
                            command: String::new(),
                            sync_id,
                            setting,
                            enabled: None,
                            error: Some(format!(
                                "session worker ended while changing {}; reconnect to refresh the session state",
                                setting.label()
                            )),
                            uncertain: true,
                        },
                    ));
                }
                let task = tab.worker.take().expect("worker checked above");
                // Taking the worker means this block rewrites the tab state, the
                // status line and possibly the transcript; without a repaint the
                // spinner and "Working…" border would stay on screen forever.
                changed = true;
                match task.await {
                    Ok(Ok(())) => {
                        tab.app.model_switch_pending = false;
                        tab.app.thinking_switch_pending = false;
                        tab.app.agent_setting_pending = None;
                        tab.app.manual_compaction_pending = false;
                        tab.app.state = RunState::Unavailable;
                        tab.app.status = "Session ended · close this tab to continue".to_owned();
                    }
                    Ok(Err(error)) => {
                        tab.app.model_switch_pending = false;
                        tab.app.thinking_switch_pending = false;
                        tab.app.agent_setting_pending = None;
                        tab.app.manual_compaction_pending = false;
                        tab.app.transcript.push_str(&format!(
                            "\n[session error] {}\n",
                            sanitize_terminal_text(&format!("{error:#}"))
                        ));
                        tab.app.state = RunState::Unavailable;
                        tab.app.status =
                            "Session unavailable · close this tab to continue".to_owned();
                    }
                    Err(error) => {
                        tab.app.model_switch_pending = false;
                        tab.app.thinking_switch_pending = false;
                        tab.app.agent_setting_pending = None;
                        tab.app.manual_compaction_pending = false;
                        tab.app.transcript.push_str(&format!(
                            "\n[session task error] {}\n",
                            sanitize_terminal_text(&format!("{error:#}"))
                        ));
                        tab.app.state = RunState::Unavailable;
                        tab.app.status =
                            "Session unavailable · close this tab to continue".to_owned();
                    }
                }
                tab.app.follow_output();
            }
        }
        for (tab_id, event) in unresolved_agent_settings {
            let is_background_tab = tabs
                .get(active_tab)
                .is_none_or(|active| active.id != tab_id);
            dispatch_worker_event_with_notification(
                &mut tabs,
                tab_id,
                event,
                is_background_tab || !terminal_io.is_terminal_focused(),
                &event_tx,
            );
            // These settings events are generated here rather than received from a
            // worker channel, so nothing else marks the frame dirty.
            changed = true;
        }

        if now.saturating_duration_since(last_theme_check) >= THEME_CHECK {
            last_theme_check = now;
            if let Some(message) = theme::reload_if_changed() {
                tabs[active_tab].app.status = message;
                changed = true;
            }
        }
        if tabs.iter().any(|tab| tab.app.login.is_some()) {
            changed = true;
        }

        for terminal_event in terminal_events.drain()? {
            // Every terminal event repaints the frame, except a left drag that repeats the cell
            // or the scrollbar row the pointer already covers, and a pointer move that stays in
            // the cell it already landed on: those paint the frame that is already on screen.
            changed |= !repeats_pointer_cell(&terminal_event, &tabs[active_tab].app)
                && !repeats_transcript_drag(
                    &terminal_event,
                    &tabs[active_tab].app,
                    &last_rows.transcript,
                );
            sync_clipboard_tab(&mut tabs, active_tab, &mut clipboard_tab_id);
            let app = &mut tabs[active_tab].app;
            sync_clipboard_focus(app);
            let trust_dialog_open = trust_prompt::workspace_dialog_open(app);
            // The history search's tab keeps the tab strip: the tab keys and a press on the strip
            // switch tabs from it the way they do from any tab.
            let switches_tab = match &terminal_event {
                Event::Key(key) => {
                    let keymap = app.keymap.current();
                    keymap.matches(key, keymap::TAB_NEXT)
                        || keymap.matches(key, keymap::TAB_PREVIOUS)
                }
                Event::Mouse(mouse) => {
                    mouse.row == last_rows.tab_strip_row
                        && matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
                }
                _ => false,
            };
            if !switches_tab
                && let Some(refresh_prompt) = handle_clipboard_event(
                    &mut tabs[active_tab],
                    &terminal_event,
                    &last_rows,
                    &event_tx,
                )
            {
                if refresh_prompt {
                    let tab = &mut tabs[active_tab];
                    let path_source = prompt_path_source(tab, &hosts);
                    schedule_prompt_autocomplete(
                        &mut tab.app,
                        tab.id,
                        path_source,
                        &event_tx,
                        false,
                    );
                }
                continue;
            }
            let app = &mut tabs[active_tab].app;
            if !trust_dialog_open
                && !switches_tab
                && app.agent_view.is_none()
                && matches!(
                    &terminal_event,
                    Event::Key(_) | Event::Mouse(_) | Event::Paste(_)
                )
                && let Some(browser) = &mut app.history_search
            {
                match browser.handle_event(terminal_event, &app.keymap.current()) {
                    history_search::BrowserAction::Continue => {}
                    history_search::BrowserAction::Close => app.history_search = None,
                    history_search::BrowserAction::Open(pick) => {
                        // The picked session opens in a tab of its own, with its conversation
                        // search on the query and moved to the match; the search stays open here
                        // for that tab to come back to. A session already open in a tab is shown
                        // there, with the search open on the query.
                        let search_tab = tabs[active_tab].id;
                        let existing = if tabs[active_tab].remote_session_id.is_some() {
                            let host = tabs[active_tab].host.as_deref();
                            let session = pick.session_id.to_string();
                            tabs.iter()
                                .position(|tab| tab.is_remote_session(host, &session))
                        } else {
                            existing_local_tab(&tabs, Some(pick.session_id))
                        };
                        if let Some(position) = existing {
                            tabs[active_tab].app.search_open = Some(pick);
                            select_tab(&mut tabs, &mut active_tab, position, None);
                            open_search_pick(&mut tabs, search_tab, position, false);
                        } else {
                            let entry = pick.entry_id;
                            let session = pick.session_id;
                            tabs[active_tab].app.search_open = Some(pick);
                            let mode = hosts.mode(&tabs[active_tab]);
                            mode.request_resume_at(
                                &mut tabs,
                                &mut active_tab,
                                SessionResumeTarget::Id(session),
                                Some(entry),
                                &mut next_tab_id,
                                &event_tx,
                            );
                        }
                    }
                }
                changed = true;
                continue;
            }
            tui_plugins::bind(&mut tabs[active_tab], &tui_plugin_catalog);
            if !trust_dialog_open
                && crate::plugin_panel::dispatch(&mut tabs[active_tab], &terminal_event, &event_tx)
            {
                changed = true;
                continue;
            }
            if !trust_dialog_open
                && tui_plugins::dispatch_with_picker_hits(
                    &mut tabs[active_tab].app,
                    &terminal_event,
                    last_rows.tab_strip_row,
                    &last_rows.picker,
                )
            {
                continue;
            }
            // Hit rows are the ones the terminal is currently showing.
            let tab_hits = &last_rows.tabs;
            let transcript_rows = &last_rows.transcript;
            match terminal_event {
                Event::FocusGained => {
                    terminal_io.set_terminal_focused(true);
                }
                Event::FocusLost => {
                    terminal_io.set_terminal_focused(false);
                    // Pointer reports stop while the terminal is unfocused, so the hover it left
                    // behind ends here; an `Auto` track then fades after the hide delay.
                    set_pointer(&mut tabs[active_tab].app, &last_rows.transcript, None);
                }
                Event::Resize(columns, rows) => {
                    width = columns;
                    height = rows;
                    let resized_at = Instant::now();
                    if last_resize.is_some_and(|previous| {
                        resized_at.saturating_duration_since(previous) < RESIZE_SETTLE
                    }) {
                        resize_hold_until = Some(resized_at + RESIZE_SETTLE);
                    }
                    last_resize = Some(resized_at);
                }
                Event::Key(key)
                    if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                {
                    let tab = &mut tabs[active_tab];
                    if history_search::available(tab)
                        && prompt_editor_active(&tab.app)
                        && tab
                            .app
                            .keymap
                            .current()
                            .matches(&key, keymap::HISTORY_SEARCH)
                    {
                        history_search::open(tab, Some(hosts.mode(tab)), &event_tx, "");
                        continue;
                    }
                    if !Arc::ptr_eq(
                        &tabs[active_tab].app.host_autocomplete_items,
                        &hosts.autocomplete,
                    ) {
                        tabs[active_tab].app.host_autocomplete_items =
                            Arc::clone(&hosts.autocomplete);
                    }
                    if key.code == KeyCode::Esc {
                        tabs[active_tab].app.transcript_selection = None;
                        tabs[active_tab].app.transcript_autoscroll = None;
                    }
                    let input_width = prompt_input_width(
                        &tabs[active_tab].app,
                        editor_width(&tabs[active_tab].app, width, height),
                    );
                    let tab_id = tabs[active_tab].id;
                    let path_source = prompt_path_source(&tabs[active_tab], &hosts);
                    let host_action = if trust_dialog_open {
                        let app = &mut tabs[active_tab].app;
                        if trust_prompt::handle_workspace_key(app, key) {
                            Some(Action::None)
                        } else {
                            hosts::handle_picker_key(app, key)
                        }
                    } else {
                        let painted = (last_rows.host_task_tab == Some(tab_id))
                            .then_some(last_rows.host_task_confirmation.as_deref());
                        painted
                            .and_then(|confirmation| {
                                host_tasks::handle_painted_key(
                                    &mut tabs[active_tab].app,
                                    key,
                                    confirmation,
                                )
                            })
                            .or_else(|| hosts::handle_picker_key(&mut tabs[active_tab].app, key))
                    };
                    let login_handled = host_action.is_none()
                        && login::handle_key(&mut tabs[active_tab].app, key, &last_rows.picker);
                    let im_handled = host_action.is_none()
                        && !login_handled
                        && crate::im_setup::handle_key(&mut tabs[active_tab].app, key);
                    let panel_handled = host_action.is_some() || login_handled || im_handled;
                    let autocomplete_action = if panel_handled {
                        None
                    } else {
                        handle_prompt_autocomplete_key(&mut tabs[active_tab].app, key)
                    };
                    let autocomplete_handled = autocomplete_action.is_some();
                    let explicit_tab_autocomplete = !panel_handled
                        && autocomplete_action.is_none()
                        && tabs[active_tab]
                            .app
                            .keymap
                            .current()
                            .matches(&key, keymap::INPUT_TAB)
                        && prompt_editor_active(&tabs[active_tab].app)
                        && tabs[active_tab].app.theme_picker.is_none()
                        && extract_prompt_tab_autocomplete_key(
                            &tabs[active_tab].app.prompt,
                            tabs[active_tab].app.prompt_cursor_byte(),
                            CommandAccess::from(&tabs[active_tab].app),
                            Some(&tabs[active_tab].app),
                        )
                        .is_some_and(|key| {
                            !matches!(
                                &key.context,
                                PromptAutocompleteContext::Path
                                    | PromptAutocompleteContext::FilePath
                            ) || path_source.is_some()
                        });
                    let action = if let Some(action) = host_action {
                        action
                    } else if panel_handled {
                        Action::None
                    } else if let Some(action) = autocomplete_action {
                        action
                    } else if explicit_tab_autocomplete {
                        schedule_prompt_autocomplete(
                            &mut tabs[active_tab].app,
                            tab_id,
                            path_source.clone(),
                            &event_tx,
                            true,
                        );
                        Action::None
                    } else {
                        handle_key(&mut tabs[active_tab].app, key, input_width)
                    };
                    if !matches!(&action, Action::None) {
                        tabs[active_tab].app.cancel_prompt_autocomplete();
                    } else if !panel_handled && !autocomplete_handled && !explicit_tab_autocomplete
                    {
                        schedule_prompt_autocomplete(
                            &mut tabs[active_tab].app,
                            tab_id,
                            path_source,
                            &event_tx,
                            false,
                        );
                    }
                    if let Action::OpenHost(name) = action {
                        let app = &mut tabs[active_tab].app;
                        app.clear_prompt_text();
                        app.cursor = 0;
                        hosts
                            .open(
                                name,
                                &mut tabs,
                                &mut active_tab,
                                &mut next_tab_id,
                                &event_tx,
                            )
                            .await;
                        continue;
                    }
                    if let Action::HostTask(action) = action {
                        if matches!(action, host_tasks::TaskAction::Command(_)) {
                            tabs[active_tab].app.clear_prompt_text();
                        }
                        host_tasks::perform(
                            action,
                            &mut tabs,
                            &mut active_tab,
                            &mut next_tab_id,
                            &mut hosts,
                            &event_tx,
                        );
                        continue;
                    }
                    if let Action::HostWorkspace(action) = action {
                        hosts.workspace_action(
                            action,
                            &mut tabs,
                            &mut active_tab,
                            &mut next_tab_id,
                            &event_tx,
                        );
                        continue;
                    }
                    if let Action::PairHost(link) = action {
                        hosts.begin_pair(link, &mut tabs[active_tab], &event_tx);
                        continue;
                    }
                    if let Action::OpenRemote = action {
                        let app = &mut tabs[active_tab].app;
                        app.clear_prompt_text();
                        hosts::open_remote(app, 0);
                        continue;
                    }
                    if let Action::SetRemoteSwitches(switches) = action {
                        hosts::set_switches(
                            &mut tabs[active_tab],
                            switches,
                            set_remote_switches,
                            &event_tx,
                        );
                        continue;
                    }
                    if let Action::StartHost(transport) = action {
                        hosts::begin_hosting(
                            start_host,
                            local_pairing_admin,
                            transport,
                            &mut tabs[active_tab],
                            &event_tx,
                        );
                        continue;
                    }
                    if let Action::OpenPairedDevices = action {
                        hosts.open_devices(local_pairing_admin, &mut tabs[active_tab], &event_tx);
                        continue;
                    }
                    if let Action::ManageHost = action {
                        hosts::devices::manage(&mut tabs[active_tab], &event_tx);
                        continue;
                    }
                    if let Action::RevokePairedDevice = action {
                        hosts::devices::revoke(&mut tabs[active_tab], &event_tx);
                        continue;
                    }
                    if let Action::CopyPairingInvitation(transport, code) = action {
                        spawn_clipboard_copy(
                            &event_tx,
                            tab_id,
                            code,
                            false,
                            match transport {
                                hosts::HostTransport::Lan => ClipboardCopySource::LanPairingCode,
                                hosts::HostTransport::Relay => ClipboardCopySource::RelayInvitation,
                            },
                        );
                        continue;
                    }
                    if let Action::DecideRelayPairing(approve) = action {
                        hosts::decide_relay_pairing(&mut tabs[active_tab], approve, &event_tx);
                        continue;
                    }
                    let mode = hosts.mode_mut(&tabs[active_tab]);
                    match action {
                        Action::Quit => break 'session,
                        Action::Submit(submission) => {
                            let submitted = &submission.text;
                            // Pi records every submitted text, commands included, before it
                            // dispatches it. Up/Down then steps through the sent messages.
                            tabs[active_tab].app.add_prompt_history(submitted);
                            if let Some(steer) = tabs[active_tab].app.subagent_steer.take() {
                                let request = match steer.target {
                                    crate::SteerTarget::Run(task_id) => {
                                        tabs[active_tab].app.status = if steer.follow_up {
                                            "Queueing a follow-up for the subagent…".to_owned()
                                        } else {
                                            "Steering the subagent…".to_owned()
                                        };
                                        SessionSettingRequest::SubagentMessage {
                                            task_id,
                                            message: submitted.clone(),
                                            follow_up: steer.follow_up,
                                        }
                                    }
                                    crate::SteerTarget::Team(session) => {
                                        tabs[active_tab].app.status =
                                            "Sending to the team session…".to_owned();
                                        SessionSettingRequest::TeamMessage {
                                            session,
                                            message: submitted.clone(),
                                            mode: if steer.follow_up {
                                                "follow_up"
                                            } else {
                                                "steer"
                                            }
                                            .to_owned(),
                                        }
                                    }
                                };
                                send_subagent_request(&mut tabs[active_tab], request);
                                tabs[active_tab].app.clear_prompt_text();
                                tabs[active_tab].app.cursor = 0;
                                // A message sent from the agent page returns the keys to it.
                                if tabs[active_tab].app.agent_view.is_some() {
                                    tabs[active_tab].app.sidebar_focused = true;
                                }
                                continue;
                            }
                            if tui_plugins::execute(
                                &mut tabs[active_tab],
                                mode,
                                submitted,
                                &event_tx,
                            ) {
                                continue;
                            }
                            let reload_plugins = submitted.trim() == "/reload"
                                && reload_block_reason(&tabs[active_tab].app).is_none();
                            let outcome = submission.dispatch(CommandContext {
                                tabs: &mut tabs,
                                active_tab,
                                mode,
                                event_tx: &event_tx,
                                next_tab_id: &mut next_tab_id,
                                next_agent_setting_sync_id: &mut next_agent_setting_sync_id,
                            });
                            if reload_plugins
                                && outcome == SubmissionOutcome::Handled
                                && tui_plugin_config_dir.is_some()
                            {
                                for tab in &mut tabs {
                                    tui_plugins::unload(&mut tab.app);
                                }
                                let (catalog, warnings) = load_tui_plugins();
                                tui_plugin_catalog = catalog;
                                tui_plugins::bind(&mut tabs[active_tab], &tui_plugin_catalog);
                                if !warnings.is_empty() {
                                    let app = &mut tabs[active_tab].app;
                                    let warning = format!(
                                        " · {}",
                                        sanitize_single_line(&warnings.join(" · "))
                                    );
                                    app.set_flash(
                                        sanitize_single_line(&warnings[0]),
                                        Duration::from_secs(8),
                                    );
                                    app.status.push_str(&warning);
                                    if let Some(status) = &mut app.reload_status_pending {
                                        status.push_str(&warning);
                                    }
                                }
                            }
                            let prompt = match outcome {
                                SubmissionOutcome::PreparedPrompt(prompt) => prompt,
                                _ => submitted,
                            };
                            if outcome == SubmissionOutcome::Handled {
                                tabs[active_tab].app.follow_output();
                            } else if outcome == SubmissionOutcome::Blocked {
                                clear_submitted_command(&mut tabs[active_tab].app, submitted);
                            } else if tabs[active_tab].app.bash_running {
                                tabs[active_tab].app.status =
                                    "Wait for the running bash command to finish before submitting"
                                        .to_owned();
                            } else if tabs[active_tab].app.has_pending_session_operation() {
                                tabs[active_tab].app.status =
                                    "Wait for the current session operation to finish before submitting"
                                        .to_owned();
                            } else if tabs[active_tab].app.is_view_only() {
                                tabs[active_tab].app.status =
                                    "View-only guest · prompts are disabled".to_owned();
                            } else if tabs[active_tab].app.needs_login {
                                let app = &mut tabs[active_tab].app;
                                app.status = app.signed_out_status().to_owned();
                            } else if tabs[active_tab].app.state == RunState::Running {
                                if tabs[active_tab].app.is_multi_user() {
                                    let remote = matches!(mode, SessionMode::Remote(_));
                                    let tab = &mut tabs[active_tab];
                                    let _ = send_tui_queued_input(
                                        &mut tab.app,
                                        &tab.queue_tx,
                                        remote,
                                        QueueInputMode::FollowUp,
                                        prompt.to_owned(),
                                        prompt.to_owned(),
                                    );
                                } else {
                                    tabs[active_tab].app.status =
                                        "While running, use /steer <message> or /follow-up <message>"
                                            .to_owned();
                                }
                                tabs[active_tab].app.follow_output();
                            } else if matches!(mode, SessionMode::Remote(_))
                                && let Some(error) = remote_prompt_size_error(
                                    prompt,
                                    &tabs[active_tab].app.pending_images,
                                )
                            {
                                tabs[active_tab].app.status = error;
                                tabs[active_tab].app.follow_output();
                            } else {
                                let tab = &mut tabs[active_tab];
                                let pending_images = tab.app.pending_images.clone();
                                if start_prompt(
                                    tab,
                                    matches!(mode, SessionMode::Remote(_)),
                                    prompt,
                                    pending_images,
                                ) {
                                    tab.app.pending_images.clear();
                                    tab.app.pending_image_source_bytes = 0;
                                    tab.app.clear_prompt_text();
                                    tab.app.reset_prompt_undo_after_submit();
                                }
                            }
                            // Command handlers that bail out before touching the
                            // editor leave the submitted text in place; clear it
                            // unless the handler replaced it, e.g. `/goal edit`
                            // prefills the objective into the prompt.
                            if submitted.starts_with('/') && !tabs[active_tab].app.rename_prefill {
                                clear_submitted_command(&mut tabs[active_tab].app, submitted);
                            }
                            if let Some(target) = tabs[active_tab].app.pending_resume_session.take()
                            {
                                mode.request_resume(
                                    &mut tabs,
                                    &mut active_tab,
                                    target,
                                    &mut next_tab_id,
                                    &event_tx,
                                );
                            }
                        }
                        Action::SubmitBash {
                            command,
                            exclude_from_context,
                        } => {
                            if !tabs[active_tab].app.can_control_session() {
                                tabs[active_tab].app.status =
                                    "Direct shell commands require full session control".to_owned();
                                continue;
                            }
                            let setting_tx = tabs[active_tab].setting_tx.clone();
                            if setting_tx
                                .send(SessionSettingRequest::Bash {
                                    command: command.clone(),
                                    exclude_from_context,
                                })
                                .is_ok()
                            {
                                tabs[active_tab].app.bash_running = true;
                                tabs[active_tab].app.status = format!("Running `{command}`…");
                                let history = format!(
                                    "{}{command}",
                                    if exclude_from_context { "!!" } else { "!" }
                                );
                                tabs[active_tab].app.add_prompt_history(&history);
                                tabs[active_tab].app.clear_prompt_text();
                                tabs[active_tab].app.cursor = 0;
                                tabs[active_tab].app.reset_prompt_undo_after_submit();
                            } else {
                                tabs[active_tab].app.status =
                                    "Session unavailable · command was not sent".to_owned();
                            }
                        }
                        Action::Cancel => {
                            let tab = &mut tabs[active_tab];
                            if tab.app.is_view_only() {
                                tab.app.status =
                                    "View-only guest · cancellation is disabled".to_owned();
                            } else if tab.app.is_message_only() {
                                tab.app.status =
                                    "Message-only guest · cancellation is disabled".to_owned();
                            } else if !host_tasks::cancel_managed_task(tab, mode, &event_tx) {
                                if tab.app.bash_running {
                                    let sent = match mode {
                                        SessionMode::Local(_) => {
                                            tab.bash_control.abort_bash();
                                            true
                                        }
                                        SessionMode::Remote(_) => tab
                                            .setting_tx
                                            .send(SessionSettingRequest::AbortBash)
                                            .is_ok(),
                                    };
                                    tab.app.status = if sent {
                                        "Interrupting command · Ctrl+C again to exit".to_owned()
                                    } else {
                                        "Session unavailable · interrupt was not sent".to_owned()
                                    };
                                } else if tab.cancel_tx.send_replace(CancelCommand::User)
                                    != CancelCommand::Shutdown
                                {
                                    tab.app.clear_retry_status();
                                    tab.app.abandon_interactions();
                                    tab.app.state = RunState::Cancelling;
                                    tab.app.status = "Interrupting current request…".to_owned();
                                }
                            }
                        }
                        Action::Respond(response) => {
                            if tabs[active_tab].app.is_view_only() {
                                tabs[active_tab].app.status =
                                    "View-only guest · interactions cannot be answered".to_owned();
                            } else if tabs[active_tab].app.current_interaction().is_some_and(
                                |req| !tabs[active_tab].app.can_answer_interaction(req.kind()),
                            ) {
                                tabs[active_tab].app.status =
                                    "This interaction is waiting for another participant or the Host Owner"
                                        .to_owned();
                            } else if let Some(reply) =
                                tabs[active_tab].app.respond_to_interaction(response)
                            {
                                let delivered = tabs[active_tab]
                                    .remote_interaction_tx
                                    .as_ref()
                                    .is_some_and(|sender| sender.send(reply).is_ok());
                                if !delivered {
                                    tabs[active_tab].app.status =
                                        "Remote interaction channel is unavailable".to_owned();
                                }
                            }
                        }
                        Action::NewTab => {
                            open_new_tab(
                                &mut tabs,
                                &mut active_tab,
                                mode,
                                &event_tx,
                                &mut next_tab_id,
                            )
                            .await;
                        }
                        Action::ResumeTab(session_id) => mode.request_resume(
                            &mut tabs,
                            &mut active_tab,
                            SessionResumeTarget::Id(session_id),
                            &mut next_tab_id,
                            &event_tx,
                        ),
                        Action::Suspend => {
                            #[cfg(unix)]
                            {
                                terminal_events.suspend();
                                session.terminal_io().restore();
                                let pid = std::process::id().to_string();
                                let _ = std::process::Command::new("kill")
                                    .args(["-TSTP", &pid])
                                    .status();
                                session.reenter(preferences::current().show_hardware_cursor)?;
                                terminal_events.resume();
                            }
                            #[cfg(not(unix))]
                            {
                                tabs[active_tab].app.status =
                                    "Suspend is not supported on this platform".to_owned();
                            }
                        }
                        Action::CopyLastMessage => {
                            copy_tab_last_assistant(&mut tabs[active_tab], "/copy", &event_tx);
                        }
                        Action::CopyTranscriptSelection => {
                            let tab_id = tabs[active_tab].id;
                            // The explicit copy supersedes a copy still queued by the release.
                            tabs[active_tab].app.pending_selection_copy = None;
                            let text = tabs[active_tab]
                                .app
                                .transcript_selection
                                .and_then(|selection| transcript_rows.selected_text(&selection))
                                .filter(|text| !text.trim().is_empty());
                            match text {
                                Some(text) => {
                                    tabs[active_tab].app.status =
                                        "Copying transcript selection…".to_owned();
                                    spawn_clipboard_copy(
                                        &event_tx,
                                        tab_id,
                                        text,
                                        false,
                                        ClipboardCopySource::TranscriptSelection,
                                    );
                                    // A copied selection is done with: its highlight goes.
                                    tabs[active_tab].app.transcript_selection = None;
                                }
                                // The selection outlived the rows it was dragged over, so the key
                                // falls back to the message it copies without a selection.
                                None => {
                                    copy_tab_last_assistant(
                                        &mut tabs[active_tab],
                                        "/copy",
                                        &event_tx,
                                    );
                                }
                            }
                        }
                        Action::CopyCardSelection => {
                            let tab_id = tabs[active_tab].id;
                            tabs[active_tab].app.pending_selection_copy = None;
                            if let Some(text) = tabs[active_tab].app.selected_card_text() {
                                tabs[active_tab].app.status = "Copying card selection…".to_owned();
                                spawn_clipboard_copy(
                                    &event_tx,
                                    tab_id,
                                    text,
                                    false,
                                    ClipboardCopySource::TranscriptSelection,
                                );
                            }
                            // A copied selection is done with: its highlight goes.
                            tabs[active_tab].app.card_selection = None;
                        }
                        Action::CopyPathSelection => {
                            let tab_id = tabs[active_tab].id;
                            let app = &mut tabs[active_tab].app;
                            app.pending_selection_copy = None;
                            if let Some(path) = app.band_path_selection.take() {
                                app.status = "Copying path…".to_owned();
                                spawn_clipboard_copy(
                                    &event_tx,
                                    tab_id,
                                    path,
                                    false,
                                    ClipboardCopySource::TranscriptSelection,
                                );
                            }
                        }
                        Action::ConfirmGoal => {
                            let tab = &mut tabs[active_tab];
                            confirm_goal(&mut tab.app, &tab.setting_tx);
                        }
                        Action::SaveGoalEdit => {
                            let tab = &mut tabs[active_tab];
                            save_goal_edit(&mut tab.app, &tab.setting_tx);
                        }
                        Action::RunCommand(command) => {
                            PromptSubmission::new(command.to_owned()).dispatch(CommandContext {
                                tabs: &mut tabs,
                                active_tab,
                                mode,
                                event_tx: &event_tx,
                                next_tab_id: &mut next_tab_id,
                                next_agent_setting_sync_id: &mut next_agent_setting_sync_id,
                            });
                        }
                        Action::CopyPromptSelection => {
                            let tab_id = tabs[active_tab].id;
                            tabs[active_tab].app.pending_selection_copy = None;
                            let text = tabs[active_tab]
                                .app
                                .selected_prompt_text()
                                .filter(|text| !text.trim().is_empty());
                            match text {
                                Some(text) => {
                                    tabs[active_tab].app.status =
                                        "Copying prompt selection…".to_owned();
                                    spawn_clipboard_copy(
                                        &event_tx,
                                        tab_id,
                                        text,
                                        false,
                                        ClipboardCopySource::TranscriptSelection,
                                    );
                                    tabs[active_tab].app.prompt_selection = None;
                                }
                                // The selection covered no text, so the key falls back to the
                                // message it copies without a selection.
                                None => {
                                    copy_tab_last_assistant(
                                        &mut tabs[active_tab],
                                        "/copy",
                                        &event_tx,
                                    );
                                }
                            }
                        }
                        Action::SaveRemoteProjectPluginTrust(update) => {
                            if let SessionMode::Remote(remote) = &*mode {
                                request_remote_project_plugin_trust(
                                    &mut tabs[active_tab],
                                    &remote.peer,
                                    Some(update),
                                    &event_tx,
                                );
                            }
                        }
                        Action::RenameSession { session_id, name } => match &*mode {
                            SessionMode::Local(local) => rename_picked_session(
                                &mut tabs,
                                active_tab,
                                &local.settings.store,
                                session_id,
                                &name,
                            ),
                            SessionMode::Remote(remote) => request_remote_saved_session_mutation(
                                &mut tabs[active_tab],
                                &remote.peer,
                                session_id,
                                SavedSessionMutation::Rename(name),
                                &event_tx,
                            ),
                        },
                        Action::DeleteSession(session_id) => match &*mode {
                            SessionMode::Local(local) => {
                                let result = local
                                    .delete_session(&tabs, session_id)
                                    .map_err(|error| format!("{error:#}"));
                                finish_saved_session_mutation(
                                    &mut tabs[active_tab].app,
                                    session_id,
                                    SavedSessionMutation::Delete,
                                    result,
                                );
                            }
                            SessionMode::Remote(remote) => {
                                let id = session_id.to_string();
                                if tabs
                                    .iter()
                                    .any(|tab| tab.is_remote_session(remote.host.as_deref(), &id))
                                {
                                    report_resume_error(
                                        &mut tabs[active_tab].app,
                                        "Close the session's tab before deleting it",
                                    );
                                } else {
                                    request_remote_saved_session_mutation(
                                        &mut tabs[active_tab],
                                        &remote.peer,
                                        session_id,
                                        SavedSessionMutation::Delete,
                                        &event_tx,
                                    );
                                }
                            }
                        },
                        Action::SetTreeLabel { target, label } => {
                            if tabs[active_tab]
                                .setting_tx
                                .send(SessionSettingRequest::EntryLabel { target, label })
                                .is_err()
                            {
                                tabs[active_tab].app.status =
                                    "Session unavailable · label change was not sent".to_owned();
                            }
                        }
                        Action::NavigateTree {
                            target,
                            summarize,
                            custom_instructions,
                        } => {
                            let tab = &mut tabs[active_tab];
                            let interrupt_running = matches!(
                                tab.app.state,
                                RunState::Running
                                    | RunState::AwaitingInteraction
                                    | RunState::Cancelling
                            );
                            if tab
                                .setting_tx
                                .send(SessionSettingRequest::NavigateTree {
                                    target,
                                    summarize,
                                    custom_instructions,
                                    interrupt_running,
                                })
                                .is_err()
                            {
                                tab.app.status =
                                    "Session unavailable · tree navigation was not requested"
                                        .to_owned();
                            } else if interrupt_running {
                                tab.app.clear_retry_status();
                                tab.app.abandon_interactions();
                                tab.app.state = RunState::Cancelling;
                                tab.app.status =
                                    "Interrupting current response before navigating…".to_owned();
                            } else {
                                tab.app.status = if summarize {
                                    "Summarizing branch and navigating…".to_owned()
                                } else {
                                    "Navigating session tree…".to_owned()
                                };
                            }
                        }
                        Action::Checkpoint(request) => {
                            let tab = &mut tabs[active_tab];
                            if tab
                                .setting_tx
                                .send(SessionSettingRequest::Checkpoint(request))
                                .is_err()
                            {
                                tab.app.status =
                                    "Session unavailable · checkpoint request was not sent"
                                        .to_owned();
                            }
                        }
                        Action::OpenTree => {
                            let session_id = tabs[active_tab].session_id;
                            let tab_id = tabs[active_tab].id;
                            match &*mode {
                                SessionMode::Local(_) => {
                                    let reader = tabs[active_tab].session_reader.clone();
                                    request_branch_tree(
                                        &mut tabs[active_tab].app,
                                        tab_id,
                                        reader,
                                        session_id,
                                        &event_tx,
                                    );
                                }
                                SessionMode::Remote(_) => {
                                    if tabs[active_tab]
                                        .setting_tx
                                        .send(SessionSettingRequest::LoadTree)
                                        .is_ok()
                                    {
                                        tabs[active_tab].app.status =
                                            "Loading remote session tree…".to_owned();
                                    } else {
                                        tabs[active_tab].app.status =
                                            "Remote session unavailable · tree was not requested"
                                                .to_owned();
                                    }
                                }
                            }
                        }
                        Action::OpenFork => {
                            handle_tui_fork_command(&mut tabs[active_tab], &event_tx, "/fork");
                        }
                        Action::OpenResume => {
                            let tab = &tabs[active_tab];
                            let current_dir = tab.autocomplete_root.clone();
                            let workspace = tab.remote_workspace.clone();
                            let session_id = tab
                                .session_id
                                .or_else(|| tab.remote_session_id.as_deref()?.parse().ok());
                            let tab_id = tab.id;
                            handle_tui_resume_command(
                                &mut tabs[active_tab].app,
                                tab_id,
                                match &*mode {
                                    SessionMode::Local(local) => {
                                        ResumeListSource::Local(&local.settings.store)
                                    }
                                    SessionMode::Remote(remote) => {
                                        ResumeListSource::Remote(&remote.peer, workspace.as_deref())
                                    }
                                },
                                current_dir,
                                session_id,
                                &event_tx,
                                "/resume",
                            );
                        }
                        Action::CloseTab => {
                            if let Some(key) = tabs[active_tab].app.agent_view.clone() {
                                tabs[active_tab].app.close_agent_tab(&key);
                            } else if close_tab_at(
                                active_tab,
                                &mut tabs,
                                &mut active_tab,
                                mode,
                                &event_tx,
                                &mut event_rx,
                                &mut deferred_events,
                                &mut next_tab_id,
                            )
                            .await?
                            {
                                break 'session;
                            }
                        }
                        Action::Subagent(request) => {
                            send_subagent_request(&mut tabs[active_tab], request);
                        }
                        Action::ReturnToSearch => {
                            // The tab the history search opened closes, and the search's tab,
                            // still showing its results, comes back to the front.
                            let search_tab = tabs[active_tab].app.return_to_search;
                            if close_tab_at(
                                active_tab,
                                &mut tabs,
                                &mut active_tab,
                                mode,
                                &event_tx,
                                &mut event_rx,
                                &mut deferred_events,
                                &mut next_tab_id,
                            )
                            .await?
                            {
                                break 'session;
                            }
                            if let Some(position) =
                                search_tab.and_then(|id| tabs.iter().position(|tab| tab.id == id))
                            {
                                active_tab = position;
                                reset_double_key_timers(&mut tabs[active_tab].app);
                            }
                        }
                        Action::NextTab => cycle_tab(&mut tabs, &mut active_tab, true),
                        Action::PreviousTab => cycle_tab(&mut tabs, &mut active_tab, false),
                        Action::CycleModel(direction) => {
                            let setting_tx = tabs[active_tab].setting_tx.clone();
                            cycle_tui_model(&mut tabs[active_tab].app, &setting_tx, direction);
                        }
                        Action::OpenModelPicker => open_model_picker(&mut tabs[active_tab].app),
                        Action::SaveFrameMargins(margins) => {
                            let app = &mut tabs[active_tab].app;
                            app.status = match preferences::set_frame_margins(margins) {
                                Ok(()) => {
                                    app.frame_margins_draft = None;
                                    "TUI margins saved".to_owned()
                                }
                                Err(error) => format!(
                                    "Could not save TUI margins: {}",
                                    sanitize_terminal_text(&format!("{error:#}"))
                                ),
                            };
                        }
                        Action::SaveCompactionThreshold(percent) => {
                            save_compaction_threshold(&mut tabs, active_tab, mode, percent);
                        }
                        Action::Settings(row) => {
                            let setting_tx = tabs[active_tab].setting_tx.clone();
                            let queue_control = tabs[active_tab].queue_control.clone();
                            match row {
                                SettingsRow::Model => {
                                    open_model_picker(&mut tabs[active_tab].app);
                                }
                                SettingsRow::Theme => {
                                    handle_tui_theme_command(&mut tabs[active_tab].app, "/theme");
                                }
                                SettingsRow::ModelThinking => {
                                    open_model_thinking_picker(&mut tabs[active_tab].app);
                                }
                                SettingsRow::TuiMode => {
                                    let value =
                                        app_tui_preferences(&tabs[active_tab].app).next_tui_mode();
                                    tabs[active_tab].app.status =
                                        match preferences::set_tui_mode(value) {
                                            Ok(()) => format!(
                                                "TUI mode: {} · restart to apply",
                                                value.as_str()
                                            ),
                                            Err(error) => format!(
                                                "TUI mode: {} · could not save: {}",
                                                value.as_str(),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::FrameMargins => {
                                    let app = &mut tabs[active_tab].app;
                                    app.frame_margins_draft = Some(preferences::frame_margins());
                                    app.status = "TUI margins".to_owned();
                                }
                                SettingsRow::FullscreenExitOutput => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_fullscreen_exit_output();
                                    tabs[active_tab].app.status =
                                        match preferences::set_fullscreen_exit_output(value) {
                                            Ok(()) => format!(
                                                "Fullscreen exit output: {}",
                                                value.as_str()
                                            ),
                                            Err(error) => format!(
                                                "Fullscreen exit output: {} · could not save: {}",
                                                value.as_str(),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::DefaultProjectTrust => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_default_project_trust();
                                    tabs[active_tab].app.status =
                                        match preferences::set_default_project_trust(value) {
                                            Ok(()) => {
                                                format!("Default project trust: {}", value.as_str())
                                            }
                                            Err(error) => format!(
                                                "Default project trust: {} · could not save: {}",
                                                value.as_str(),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::ThinkingLevel => {
                                    cycle_tui_thinking_level(
                                        &mut tabs[active_tab].app,
                                        &setting_tx,
                                    );
                                }
                                SettingsRow::CompactionThreshold => {
                                    let app = &mut tabs[active_tab].app;
                                    if app.compaction_threshold_path.is_some() {
                                        app.compaction_threshold_draft =
                                            Some(CompactionThresholdDraft {
                                                percent: app.compaction_trigger_percent,
                                            });
                                    }
                                }
                                SettingsRow::AutoCompaction | SettingsRow::AutoRetry => {
                                    let setting = if row == SettingsRow::AutoCompaction {
                                        AutoAgentSetting::Compaction
                                    } else {
                                        AutoAgentSetting::Retry
                                    };
                                    let enabled = match setting {
                                        AutoAgentSetting::Compaction => {
                                            !tabs[active_tab].app.auto_compaction_enabled
                                        }
                                        AutoAgentSetting::Retry => {
                                            !tabs[active_tab].app.auto_retry_enabled
                                        }
                                    };
                                    let command = format!(
                                        "/{} {}",
                                        match setting {
                                            AutoAgentSetting::Compaction => "auto-compact",
                                            AutoAgentSetting::Retry => "auto-retry",
                                        },
                                        if enabled { "on" } else { "off" }
                                    );
                                    let sync_id = next_agent_setting_sync_id;
                                    if handle_tui_agent_setting_command(
                                        &mut tabs[active_tab].app,
                                        &setting_tx,
                                        &command,
                                        sync_id,
                                    ) {
                                        next_agent_setting_sync_id =
                                            next_agent_setting_sync_id.wrapping_add(1).max(1);
                                        if tabs[active_tab].app.agent_setting_sync_id
                                            == Some(sync_id)
                                            && let Some(setting) =
                                                tabs[active_tab].app.agent_setting_pending
                                        {
                                            save_agent_setting_default(
                                                &mut tabs[active_tab].app,
                                                setting,
                                                enabled,
                                            );
                                            let source_tab_id = tabs[active_tab].id;
                                            tabs[active_tab].app.agent_setting_sync_owner =
                                                Some(source_tab_id);
                                            let host = tabs[active_tab].host.clone();
                                            let remote_session_id =
                                                tabs[active_tab].remote_session_id.clone();
                                            if let Some(session_id) = remote_session_id.as_deref() {
                                                for tab in &mut tabs {
                                                    if tab.id != source_tab_id
                                                        && tab.is_remote_session(
                                                            host.as_deref(),
                                                            session_id,
                                                        )
                                                    {
                                                        tab.app.shared_agent_setting_pending =
                                                            Some(SharedAgentSettingPending {
                                                                sync_id,
                                                                setting,
                                                                owner_tab_id: source_tab_id,
                                                                uncertain: false,
                                                            });
                                                        tab.app.status = format!(
                                                            "Waiting for {} update in Tab {}",
                                                            setting.label(),
                                                            source_tab_id
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                SettingsRow::TaskCompletionNotifications => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_task_completion_notification_mode();
                                    tabs[active_tab].app.task_completion_notification_mode = value;
                                    tabs[active_tab].app.status =
                                        match preferences::set_task_completion_notification_mode(
                                            value,
                                        ) {
                                            Ok(()) => format!(
                                                "Task completion notifications: {}",
                                                value.as_str()
                                            ),
                                            Err(error) => format!(
                                                "Task completion notifications: {} · could not save: {}",
                                                value.as_str(),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::SteeringMode => {
                                    let value = next_queue_mode(tabs[active_tab].app.steering_mode);
                                    handle_tui_queue_mode_command(
                                        &mut tabs[active_tab].app,
                                        queue_control.as_ref(),
                                        &setting_tx,
                                        QueueInputMode::Steer,
                                        value,
                                    );
                                }
                                SettingsRow::FollowUpMode => {
                                    let value =
                                        next_queue_mode(tabs[active_tab].app.follow_up_mode);
                                    handle_tui_queue_mode_command(
                                        &mut tabs[active_tab].app,
                                        queue_control.as_ref(),
                                        &setting_tx,
                                        QueueInputMode::FollowUp,
                                        value,
                                    );
                                }
                                SettingsRow::Transport => {
                                    let value =
                                        next_transport(tabs[active_tab].app.preferred_transport);
                                    let local_session =
                                        tabs[active_tab].remote_session_id.is_none();
                                    set_preferred_transport(
                                        &mut tabs[active_tab].app,
                                        &theme::settings_path(),
                                        &setting_tx,
                                        value,
                                        local_session,
                                    );
                                }
                                SettingsRow::InstallTelemetry => {
                                    let value = !tabs[active_tab].app.install_telemetry;
                                    let local_session =
                                        tabs[active_tab].remote_session_id.is_none();
                                    set_install_telemetry(
                                        &mut tabs[active_tab].app,
                                        &theme::settings_path(),
                                        &setting_tx,
                                        value,
                                        local_session,
                                    );
                                }
                                SettingsRow::HttpIdleTimeout => {
                                    let timeout_ms = next_http_idle_timeout(
                                        tabs[active_tab].app.http_idle_timeout_ms,
                                    );
                                    set_http_idle_timeout(
                                        &mut tabs[active_tab].app,
                                        &theme::settings_path(),
                                        timeout_ms,
                                    );
                                }
                                SettingsRow::EditorPadding => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_editor_padding_x();
                                    tabs[active_tab].app.editor_padding_x = value;
                                    tabs[active_tab].app.status =
                                        match preferences::set_editor_padding_x(value) {
                                            Ok(()) => format!("Editor padding: {value}"),
                                            Err(error) => format!(
                                                "Editor padding: {value} · could not save: {}",
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::OutputPadding => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_output_pad();
                                    tabs[active_tab].app.output_pad = value;
                                    tabs[active_tab].app.status =
                                        match preferences::set_output_pad(value) {
                                            Ok(()) => format!("Output padding: {value}"),
                                            Err(error) => format!(
                                                "Output padding: {value} · could not save: {}",
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::AutocompleteMaxVisible => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_autocomplete_max_visible();
                                    tabs[active_tab].app.autocomplete_max_visible = value;
                                    tabs[active_tab].app.status =
                                        match preferences::set_autocomplete_max_visible(value) {
                                            Ok(()) => {
                                                format!("Autocomplete max items: {value}")
                                            }
                                            Err(error) => format!(
                                                "Autocomplete max items: {value} · could not save: {}",
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::ClearOnShrink => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_clear_on_shrink();
                                    tabs[active_tab].app.status =
                                        match preferences::set_clear_on_shrink(value) {
                                            Ok(()) => {
                                                terminal_io.set_clear_on_shrink(value);
                                                format!("Clear on shrink: {}", bool_value(value))
                                            }
                                            Err(error) => format!(
                                                "Clear on shrink: {} · could not save: {}",
                                                bool_value(value),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::HideThinking => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_hide_thinking_block();
                                    let app = &mut tabs[active_tab].app;
                                    app.show_thinking_blocks = !value;
                                    app.toggled_thinking_runs.clear();
                                    app.status = match preferences::set_hide_thinking_block(value) {
                                        Ok(()) => {
                                            format!("Hide thinking: {}", bool_value(value))
                                        }
                                        Err(error) => format!(
                                            "Hide thinking: {} · could not save: {}",
                                            bool_value(value),
                                            sanitize_terminal_text(&format!("{error:#}"))
                                        ),
                                    };
                                }
                                SettingsRow::NoticeCacheMisses => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_notice_cache_misses();
                                    let app = &mut tabs[active_tab].app;
                                    app.notice_cache_misses = value;
                                    app.status = match preferences::set_notice_cache_misses(value) {
                                        Ok(()) => {
                                            format!("Cache miss notices: {}", bool_value(value))
                                        }
                                        Err(error) => format!(
                                            "Cache miss notices: {} · could not save: {}",
                                            bool_value(value),
                                            sanitize_terminal_text(&format!("{error:#}"))
                                        ),
                                    };
                                }
                                SettingsRow::NoticeCacheWarming => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_notice_cache_warming();
                                    let app = &mut tabs[active_tab].app;
                                    app.notice_cache_warming = value;
                                    app.status = match preferences::set_notice_cache_warming(value)
                                    {
                                        Ok(()) => {
                                            format!("Cache warming notices: {}", bool_value(value))
                                        }
                                        Err(error) => format!(
                                            "Cache warming notices: {} · could not save: {}",
                                            bool_value(value),
                                            sanitize_terminal_text(&format!("{error:#}"))
                                        ),
                                    };
                                }
                                SettingsRow::NoticeCompactionCosts => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_notice_compaction_costs();
                                    let app = &mut tabs[active_tab].app;
                                    app.notice_compaction_costs = value;
                                    app.status =
                                        match preferences::set_notice_compaction_costs(value) {
                                            Ok(()) => format!(
                                                "Compaction cost notices: {}",
                                                bool_value(value)
                                            ),
                                            Err(error) => format!(
                                                "Compaction cost notices: {} · could not save: {}",
                                                bool_value(value),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::NoticeReasoningDrops => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_notice_reasoning_drops();
                                    let app = &mut tabs[active_tab].app;
                                    app.notice_reasoning_drops = value;
                                    app.status = match preferences::set_notice_reasoning_drops(
                                        value,
                                    ) {
                                        Ok(()) => format!(
                                            "Dropped reasoning notices: {}",
                                            bool_value(value)
                                        ),
                                        Err(error) => format!(
                                            "Dropped reasoning notices: {} · could not save: {}",
                                            bool_value(value),
                                            sanitize_terminal_text(&format!("{error:#}"))
                                        ),
                                    };
                                }
                                SettingsRow::ShowTips => {
                                    let value =
                                        app_tui_preferences(&tabs[active_tab].app).next_show_tips();
                                    for tab in &mut tabs {
                                        tab.app.show_tips = value;
                                    }
                                    tabs[active_tab].app.status =
                                        match preferences::set_show_tips(value) {
                                            Ok(()) => format!("Show tips: {}", bool_value(value)),
                                            Err(error) => format!(
                                                "Show tips: {} · could not save: {}",
                                                bool_value(value),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::QuietStartup => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_quiet_startup();
                                    tabs[active_tab].app.quiet_startup = value;
                                    tabs[active_tab].app.status =
                                        match preferences::set_quiet_startup(value) {
                                            Ok(()) => {
                                                format!("Quiet startup: {}", bool_value(value))
                                            }
                                            Err(error) => format!(
                                                "Quiet startup: {} · could not save: {}",
                                                bool_value(value),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::DoubleEscape => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_double_escape_action();
                                    tabs[active_tab].app.double_escape_action = value;
                                    tabs[active_tab].app.status =
                                        match preferences::set_double_escape_action(value) {
                                            Ok(()) => {
                                                format!("Double-escape action: {}", value.as_str())
                                            }
                                            Err(error) => format!(
                                                "Double-escape action: {} · could not save: {}",
                                                value.as_str(),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::TreeFilter => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_tree_filter_mode();
                                    tabs[active_tab].app.tree_filter_mode = value;
                                    tabs[active_tab].app.status =
                                        match preferences::set_tree_filter_mode(value) {
                                            Ok(()) => {
                                                format!("Tree filter: {}", value.label())
                                            }
                                            Err(error) => format!(
                                                "Tree filter: {} · could not save: {}",
                                                value.label(),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::SkillCommands => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_enable_skill_commands();
                                    let tab = &mut tabs[active_tab];
                                    tab.app.enable_skill_commands = value;
                                    if let Some(resources) = tab.local_resources.as_ref() {
                                        tab.app.prompt_resource_items =
                                            resources.autocomplete_items(value);
                                    }
                                    tab.app.status =
                                        match preferences::set_enable_skill_commands(value) {
                                            Ok(()) => {
                                                format!("Skill commands: {}", bool_value(value))
                                            }
                                            Err(error) => format!(
                                                "Skill commands: {} · could not save: {}",
                                                bool_value(value),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::ShowImages => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_show_images();
                                    let app = &mut tabs[active_tab].app;
                                    app.show_images = value;
                                    app.sync_image_preview_settings();
                                    app.status = match preferences::set_show_images(value) {
                                        Ok(()) => format!("Show images: {}", bool_value(value)),
                                        Err(error) => format!(
                                            "Show images: {} · could not save: {}",
                                            bool_value(value),
                                            sanitize_terminal_text(&format!("{error:#}"))
                                        ),
                                    };
                                }
                                SettingsRow::ImageWidth => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_image_width_cells();
                                    let app = &mut tabs[active_tab].app;
                                    app.image_width_cells = value;
                                    app.sync_image_preview_settings();
                                    app.status = match preferences::set_image_width_cells(value) {
                                        Ok(()) => format!("Image width: {value}"),
                                        Err(error) => format!(
                                            "Image width: {value} · could not save: {}",
                                            sanitize_terminal_text(&format!("{error:#}"))
                                        ),
                                    };
                                }
                                SettingsRow::AutoResizeImages => {
                                    let tab = &mut tabs[active_tab];
                                    let app = &mut tab.app;
                                    let value = app_tui_preferences(app).next_auto_resize_images();
                                    if let Some(access) = &app.remote_access {
                                        app.status = if access.is_view_only()
                                            || !app.remote_image_auto_resize_known
                                        {
                                            "Auto-resize images: unavailable".to_owned()
                                        } else if send_image_auto_resize_request(
                                            &setting_tx,
                                            value,
                                            access.session_id().is_none(),
                                        ) {
                                            "Updating auto-resize images…".to_owned()
                                        } else {
                                            "Auto-resize images: session unavailable".to_owned()
                                        };
                                    } else {
                                        app.auto_resize_images = value;
                                        let saved = preferences::set_auto_resize_images(value);
                                        let applied =
                                            tab.session_reader.as_ref().is_some_and(|reader| {
                                                reader.image_auto_resize().set(value, false).is_ok()
                                            });
                                        app.status = match (saved, applied) {
                                            (Ok(()), true) => {
                                                format!("Auto-resize images: {}", bool_value(value))
                                            }
                                            (Ok(()), false) => format!(
                                                "Auto-resize images: {} · session unavailable",
                                                bool_value(value)
                                            ),
                                            (Err(error), _) => format!(
                                                "Auto-resize images: {} · could not save: {}",
                                                bool_value(value),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                    }
                                }
                                SettingsRow::BlockImages => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_block_images();
                                    let app = &mut tabs[active_tab].app;
                                    app.block_images = value;
                                    app.sync_image_preview_settings();
                                    app.status = match preferences::set_block_images(value) {
                                        Ok(()) => format!("Block images: {}", bool_value(value)),
                                        Err(error) => format!(
                                            "Block images: {} · could not save: {}",
                                            bool_value(value),
                                            sanitize_terminal_text(&format!("{error:#}"))
                                        ),
                                    };
                                }
                                SettingsRow::HardwareCursor => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_show_hardware_cursor();
                                    let app = &mut tabs[active_tab].app;
                                    app.show_hardware_cursor = value;
                                    app.status = match preferences::set_show_hardware_cursor(value)
                                    {
                                        Ok(()) => {
                                            format!("Show hardware cursor: {}", bool_value(value))
                                        }
                                        Err(error) => format!(
                                            "Show hardware cursor: {} · could not save: {}",
                                            bool_value(value),
                                            sanitize_terminal_text(&format!("{error:#}"))
                                        ),
                                    };
                                }
                                SettingsRow::TerminalProgress => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_show_terminal_progress();
                                    let app = &mut tabs[active_tab].app;
                                    app.show_terminal_progress = value;
                                    app.status =
                                        match preferences::set_show_terminal_progress(value) {
                                            Ok(()) => {
                                                format!("Terminal progress: {}", bool_value(value))
                                            }
                                            Err(error) => format!(
                                                "Terminal progress: {} · could not save: {}",
                                                bool_value(value),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::Scrollbar => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_fullscreen_scrollbar();
                                    let app = &mut tabs[active_tab].app;
                                    app.scrollbar_mode = value;
                                    app.status = match preferences::set_fullscreen_scrollbar(value)
                                    {
                                        Ok(()) => {
                                            format!("Fullscreen scrollbar: {}", value.as_str())
                                        }
                                        Err(error) => format!(
                                            "Fullscreen scrollbar: {} · could not save: {}",
                                            value.as_str(),
                                            sanitize_terminal_text(&format!("{error:#}"))
                                        ),
                                    };
                                }
                                SettingsRow::CopyBehavior => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_fullscreen_copy_on_select();
                                    let app = &mut tabs[active_tab].app;
                                    app.copy_on_select = value;
                                    // A copy still queued by the release belongs to the behavior that
                                    // was just left.
                                    app.pending_selection_copy = None;
                                    let label = copy_behavior_value(value);
                                    app.status =
                                        match preferences::set_fullscreen_copy_on_select(value) {
                                            Ok(()) => format!("Copy behavior: {label}"),
                                            Err(error) => format!(
                                                "Copy behavior: {label} · could not save: {}",
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::WheelScroll => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_fullscreen_wheel_scroll_lines();
                                    let app = &mut tabs[active_tab].app;
                                    app.wheel_scroll_lines = value;
                                    let label = match value {
                                        Some(lines) => lines.to_string(),
                                        None => "auto".to_owned(),
                                    };
                                    app.status =
                                        match preferences::set_fullscreen_wheel_scroll_lines(value)
                                        {
                                            Ok(()) => format!("Wheel scroll lines: {label}"),
                                            Err(error) => format!(
                                                "Wheel scroll lines: {label} · could not save: {}",
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::Mermaid => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_markdown_mermaid();
                                    tabs[active_tab].app.status =
                                        match preferences::set_markdown_mermaid(value) {
                                            Ok(()) => {
                                                format!("Mermaid diagrams: {}", value.as_str())
                                            }
                                            Err(error) => format!(
                                                "Mermaid diagrams: {} · could not save: {}",
                                                value.as_str(),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::CodeIndent => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_markdown_code_block_indent();
                                    tabs[active_tab].app.status =
                                        match preferences::set_markdown_code_block_indent(value) {
                                            Ok(()) => format!(
                                                "Code block indent: {:?}",
                                                preferences::markdown_code_block_indent()
                                            ),
                                            Err(error) => format!(
                                                "Code block indent: could not save: {}",
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::Plugin(index) => {
                                    tui_plugins::execute_settings(
                                        &mut tabs[active_tab],
                                        mode,
                                        index,
                                        &event_tx,
                                    );
                                }
                                // These rows open their submenus in the key handler.
                                SettingsRow::Warnings | SettingsRow::DefaultPermissions => {}
                            }
                        }
                        Action::SelectModel { value, speed } => {
                            let setting_tx = tabs[active_tab].setting_tx.clone();
                            select_tui_model(&mut tabs[active_tab].app, &setting_tx, &value, speed);
                        }
                        Action::SaveRoleModel(model) => {
                            role_models::save(mode, &mut tabs, active_tab, model);
                        }
                        Action::PasteClipboard => {
                            let tab_id = tabs[active_tab].id;
                            request_clipboard_paste(&mut tabs[active_tab].app, tab_id, &event_tx);
                        }
                        Action::CycleThinkingLevel => {
                            let setting_tx = tabs[active_tab].setting_tx.clone();
                            cycle_tui_thinking_level(&mut tabs[active_tab].app, &setting_tx);
                        }
                        Action::ToggleProgressDetails => {
                            tabs[active_tab].app.toggle_pinned_plan();
                        }
                        Action::ToggleToolDetails => {
                            tabs[active_tab].app.toggle_all_tool_details();
                        }
                        Action::ToggleThinkingBlocks => {
                            conversation::toggle_thinking_blocks(&mut tabs[active_tab].app);
                        }
                        Action::SetThinking(selection) => {
                            tabs[active_tab].app.thinking_picker = None;
                            let setting_tx = tabs[active_tab].setting_tx.clone();
                            let command =
                                format!("/thinking {}", thinking_selection_label(selection));
                            request_thinking_selection(
                                &mut tabs[active_tab].app,
                                &setting_tx,
                                selection,
                                &command,
                            );
                        }
                        Action::SaveThinkingLevel(selection) => {
                            let app = &mut tabs[active_tab].app;
                            app.status = thinking_save_status(selection, &theme::settings_path());
                        }
                        Action::QueueSteer => {
                            let queue_tx = tabs[active_tab].queue_tx.clone();
                            queue_steer_prompt(
                                &mut tabs[active_tab].app,
                                &queue_tx,
                                matches!(mode, SessionMode::Remote(_)),
                            );
                        }
                        Action::QueueFollowUp => {
                            let queue_tx = tabs[active_tab].queue_tx.clone();
                            queue_follow_up_prompt(
                                &mut tabs[active_tab].app,
                                &queue_tx,
                                matches!(mode, SessionMode::Remote(_)),
                            );
                        }
                        Action::Dequeue => {
                            let tab = &mut tabs[active_tab];
                            match tab.dequeue_tx.send(()) {
                                Ok(()) => {
                                    tab.app.status = "Restoring queued messages…".to_owned();
                                }
                                Err(_) => {
                                    tab.app.status =
                                        "Session unavailable · queued messages were not restored"
                                            .to_owned();
                                }
                            }
                        }
                        Action::ExternalEditor => {
                            terminal_events.suspend();
                            run_external_editor(&mut tabs[active_tab].app, &session);
                            terminal_events.resume();
                        }
                        Action::FocusToolDetails => {
                            tabs[active_tab].app.focus_tool_details();
                        }
                        Action::ExitToolDetailFocus => {
                            tabs[active_tab].app.exit_tool_detail_focus();
                        }
                        Action::MoveToolDetailFocus(direction) => {
                            tabs[active_tab].app.move_tool_detail_focus(direction);
                        }
                        Action::ToggleFocusedToolDetail => {
                            tabs[active_tab].app.toggle_focused_tool_detail();
                        }
                        Action::ExpandFocusedToolDetail => {
                            tabs[active_tab].app.set_focused_tool_detail_expanded(true);
                        }
                        Action::CollapseFocusedToolDetail => {
                            tabs[active_tab].app.set_focused_tool_detail_expanded(false);
                        }
                        Action::ToggleAccess => match &*mode {
                            SessionMode::Remote(remote) => {
                                let session_id = tabs[active_tab]
                                    .remote_session_id
                                    .clone()
                                    .context("remote tab has no session ID")?;
                                let panel = open_access_panel(
                                    &remote.peer,
                                    remote.access.clone(),
                                    session_id,
                                    tabs[active_tab].app.participants.clone(),
                                )
                                .await;
                                tabs[active_tab].app.access_panel = Some(panel);
                            }
                            SessionMode::Local(_) => {
                                tabs[active_tab].app.status =
                                    "Sharing controls require --server mode".to_owned();
                            }
                        },
                        Action::Access(access_action) => match access_action {
                            AccessAction::Close => {
                                tabs[active_tab].app.access_panel = None;
                            }
                            action => match &*mode {
                                SessionMode::Remote(remote) => {
                                    if let Some(panel) = tabs[active_tab].app.access_panel.as_mut()
                                    {
                                        handle_access_action(panel, action, &remote.peer).await;
                                    }
                                }
                                SessionMode::Local(_) => {}
                            },
                        },
                        Action::ApplyScopedModels(models) => {
                            let tab = &mut tabs[active_tab];
                            if tab
                                .setting_tx
                                .send(SessionSettingRequest::ScopedModels {
                                    models,
                                    save_default: false,
                                })
                                .is_err()
                            {
                                tab.app.status =
                                    "Session unavailable · model scope was not applied".to_owned();
                            }
                        }
                        Action::SaveScopedModels(save) => {
                            let tab = &mut tabs[active_tab];
                            let app = &mut tab.app;
                            let models = match save {
                                ScopedModelsSave::Clear => Vec::new(),
                                ScopedModelsSave::Persist(models) => models,
                            };
                            if app.remote_access.is_some() {
                                if !app.can_save_model_scope() {
                                    app.status = "Model scope applies to this session".to_owned();
                                } else if tab
                                    .setting_tx
                                    .send(SessionSettingRequest::ScopedModels {
                                        models,
                                        save_default: true,
                                    })
                                    .is_ok()
                                {
                                    app.status =
                                        "Saving model scope on the connected Core…".to_owned();
                                } else {
                                    app.status = "Session unavailable · model scope was not saved"
                                        .to_owned();
                                }
                            } else {
                                let result = if models.is_empty() {
                                    vanora_core::runtime::clear_enabled_models()
                                } else {
                                    vanora_core::runtime::persist_enabled_models(
                                        &vanora_core::runtime::scoped_model_patterns(&models),
                                    )
                                };
                                if result.is_ok()
                                    && let SessionMode::Local(local) = mode
                                {
                                    local.settings.scoped_models = models.clone();
                                }
                                app.handle_worker_event(UiEvent::ScopedModelsFinished {
                                    result: result.map_err(|error| format!("{error:#}")),
                                    saved: Some(models),
                                });
                            }
                        }
                        Action::Durable(action) => match &*mode {
                            SessionMode::Remote(remote)
                                if matches!(&remote.access, RemoteAccess::Owner) =>
                            {
                                let peer = remote.peer.clone();
                                match action {
                                    DurableAction::Refresh => request_durable_tasks(
                                        peer,
                                        tabs[active_tab].id,
                                        event_tx.clone(),
                                    ),
                                    DurableAction::OpenDetail(task_id) => {
                                        request_durable_task_detail(
                                            peer,
                                            tabs[active_tab].id,
                                            task_id,
                                            event_tx.clone(),
                                        );
                                    }
                                    DurableAction::LoadNextPage {
                                        task_id,
                                        conversation_id,
                                        after,
                                    } => request_durable_entries_page(
                                        peer,
                                        tabs[active_tab].id,
                                        task_id,
                                        conversation_id,
                                        after,
                                        event_tx.clone(),
                                    ),
                                }
                            }
                            _ => {
                                tabs[active_tab].app.status =
                                    "Durable is owner/server-only · this tab cannot access it"
                                        .to_owned();
                            }
                        },
                        Action::OpenHost(_)
                        | Action::HostTask(_)
                        | Action::HostWorkspace(_)
                        | Action::PairHost(..)
                        | Action::OpenRemote
                        | Action::SetRemoteSwitches(_)
                        | Action::ManageHost
                        | Action::OpenPairedDevices
                        | Action::RevokePairedDevice
                        | Action::StartHost(_)
                        | Action::CopyPairingInvitation(..)
                        | Action::DecideRelayPairing(_)
                        | Action::None => {}
                    }
                    if let Some((source_id, point)) = tabs[active_tab].app.pending_branch.take() {
                        let mode = hosts.mode(&tabs[active_tab]);
                        mode.request_branch(
                            &mut tabs[active_tab],
                            source_id,
                            point,
                            &mut next_tab_id,
                            &event_tx,
                        );
                    }
                }
                Event::Mouse(mouse) if trust_dialog_open => {
                    if let Some(trust_prompt::WorkspaceTrustPrompt::Manage(manager)) =
                        &mut tabs[active_tab].app.local_workspace_trust
                    {
                        manager.handle_mouse(mouse);
                    }
                }
                Event::Mouse(_)
                    if matches!(
                        tabs[active_tab].app.host_picker,
                        Some(hosts::HostPicker::ShowInvitation(_))
                    ) => {}
                Event::Mouse(mouse) => match mouse.kind {
                    MouseEventKind::Down(MouseButton::Left) => {
                        // Every press drops the previous drag; a press in the transcript starts a
                        // new one, and a press without motion keeps today's click behaviour.
                        conversation::clear_gestures(&mut tabs[active_tab].app);
                        tabs[active_tab].app.prompt_selection = None;
                        tabs[active_tab].app.band_path_selection = None;
                        // A press outside the sidebar and its page gives the keys back to the
                        // composer before it does whatever else it does there.
                        if mouse.row != last_rows.tab_strip_row
                            && tabs[active_tab].app.press_outside_agents(
                                last_rows.sidebar.contains(mouse.column, mouse.row),
                                mouse.row,
                            )
                        {
                            changed = true;
                        }
                        // A docked picker keeps a press on its own rows: the press selected the
                        // row, or it is the picker's confirm key, which runs through the key path
                        // on the next turn so the mouse and the keyboard share one activation.
                        let picker_press = handle_picker_mouse(
                            &mut tabs[active_tab].app,
                            &last_rows.picker,
                            mouse,
                        );
                        if let PickerMouseEvent::Key(key) = &picker_press {
                            terminal_events.defer(Event::Key(*key));
                        }
                        let autocomplete_press = last_rows
                            .autocomplete
                            .iter()
                            .find(|(row, _)| *row == mouse.row)
                            .map(|(_, index)| *index);
                        if !matches!(picker_press, PickerMouseEvent::Ignored) {
                            // The picker took the press; no tab, link or selection starts from it.
                        } else if last_rows.sidebar.contains(mouse.column, mouse.row) {
                            // A press on an agents sidebar entry selects it, and a second one
                            // opens it; a press elsewhere on the panel focuses it.
                            let app = &mut tabs[active_tab].app;
                            let action = if let Some(key) =
                                last_rows.sidebar.toggle_at(mouse.column, mouse.row)
                            {
                                // A press on an agent's chevron shows or hides its conversation
                                // in place, and selects it.
                                let key = key.clone();
                                let action =
                                    (!app.sidebar_focused).then(|| app.focus_agents()).flatten();
                                app.select_agent(key.clone());
                                app.toggle_sidebar_preview(&key);
                                action
                            } else {
                                match last_rows.sidebar.entry_at(mouse.column, mouse.row) {
                                    Some(key) => app.click_agent(key.clone()),
                                    None if !app.sidebar_focused => app.focus_agents(),
                                    None => None,
                                }
                            };
                            if let Some(Action::Subagent(request)) = action {
                                send_subagent_request(&mut tabs[active_tab], request);
                            }
                            changed = true;
                        } else if let Some(index) = autocomplete_press {
                            // A press on a candidate selects it and completes it, the way Tab
                            // does, through the key path on the next turn.
                            if let Some(menu) = &mut tabs[active_tab].app.prompt_autocomplete_menu {
                                menu.selected = index.min(menu.items.len().saturating_sub(1));
                            }
                            terminal_events
                                .defer(Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)));
                        } else if let Some(target) = last_rows.band_target(mouse.row, mouse.column)
                        {
                            // A segment of the status band opens what it names; see
                            // `status_band`.
                            let mode = hosts.mode_mut(&tabs[active_tab]);
                            crate::status_band::press_band_target(
                                target,
                                CommandContext {
                                    tabs: &mut tabs,
                                    active_tab,
                                    mode,
                                    event_tx: &event_tx,
                                    next_tab_id: &mut next_tab_id,
                                    next_agent_setting_sync_id: &mut next_agent_setting_sync_id,
                                },
                                Instant::now(),
                            );
                            changed = true;
                        } else if last_rows.goal_rule == Some(mouse.row) {
                            // The pinned goal's rule opens the goal details, as `/goal` does.
                            let mode = hosts.mode_mut(&tabs[active_tab]);
                            PromptSubmission::new("/goal".to_owned()).dispatch(CommandContext {
                                tabs: &mut tabs,
                                active_tab,
                                mode,
                                event_tx: &event_tx,
                                next_tab_id: &mut next_tab_id,
                                next_agent_setting_sync_id: &mut next_agent_setting_sync_id,
                            });
                            changed = true;
                        } else if last_rows.plan_rule == Some(mouse.row) {
                            // The pinned plan's rule folds or unfolds its steps, the way a card's
                            // top border expands the card.
                            tabs[active_tab].app.toggle_pinned_plan();
                            changed = true;
                        } else if last_rows
                            .side_question
                            .is_some_and(|(first, _)| first == mouse.row)
                        {
                            // The `/btw` card's rule names the key that closes it; a click on it
                            // closes it too.
                            tabs[active_tab].app.close_side_question();
                            changed = true;
                        } else if mouse.row == last_rows.tab_strip_row
                            && last_rows
                                .history_search
                                .is_some_and(|(start, end)| (start..=end).contains(&mouse.column))
                        {
                            let tab = &mut tabs[active_tab];
                            history_search::open(tab, Some(hosts.mode(tab)), &event_tx, "");
                        } else if mouse.row == last_rows.tab_strip_row
                            && last_rows
                                .new_tab
                                .is_some_and(|(start, end)| (start..=end).contains(&mouse.column))
                        {
                            // The tab strip's `+` opens a new session, the way the new-tab key
                            // does, on the active tab's host.
                            let mode = hosts.mode(&tabs[active_tab]);
                            open_new_tab(
                                &mut tabs,
                                &mut active_tab,
                                mode,
                                &event_tx,
                                &mut next_tab_id,
                            )
                            .await;
                        } else if mouse.row == last_rows.tab_strip_row
                            && let Some(hit) = tab_hits
                                .iter()
                                .find(|hit| mouse.column >= hit.start && mouse.column <= hit.end)
                        {
                            let index = hit.index;
                            if !(hit.close_start..=hit.close_end).contains(&mouse.column) {
                                select_tab(&mut tabs, &mut active_tab, index, hit.agent.clone());
                            } else if let Some(key) = &hit.agent {
                                tabs[index].app.close_agent_tab(key);
                            } else {
                                let mode = hosts.mode(&tabs[index]);
                                if close_tab_at(
                                    index,
                                    &mut tabs,
                                    &mut active_tab,
                                    mode,
                                    &event_tx,
                                    &mut event_rx,
                                    &mut deferred_events,
                                    &mut next_tab_id,
                                )
                                .await?
                                {
                                    break 'session;
                                }
                            }
                        } else if let Some(editor) = last_rows.editor_input
                            && editor.contains(mouse)
                        {
                            // A press on the prompt input places the cursor at its cell and starts
                            // the screen selection a drag extends.
                            tabs[active_tab].app.begin_prompt_selection(editor, mouse);
                        } else {
                            let tab = &mut tabs[active_tab];
                            match conversation::press(
                                &mut tab.app,
                                &last_rows,
                                mouse,
                                Instant::now(),
                            ) {
                                conversation::PressOutcome::Redraw => changed = true,
                                conversation::PressOutcome::Unchanged => {}
                                conversation::PressOutcome::OpenPreview(id) => {
                                    let mode = hosts.mode(tab);
                                    html_preview::open(tab, mode, &event_tx, &id);
                                    changed = true;
                                }
                            }
                        }
                    }
                    MouseEventKind::Drag(MouseButton::Left) => {
                        // The repeat check above keeps a drag that paints nothing from
                        // repainting; this marks the frame the drag does change.
                        if conversation::drag(
                            &mut tabs[active_tab].app,
                            &last_rows,
                            mouse,
                            Instant::now(),
                        ) {
                            changed = true;
                        }
                        // A drag that started in the prompt extends its screen selection over the
                        // input rows; the pointer may leave them and still maps to the nearest
                        // edge.
                        if let Some(editor) = last_rows.editor_input
                            && tabs[active_tab]
                                .app
                                .apply_prompt_selection_drag(editor, mouse)
                        {
                            changed = true;
                        }
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        let released_at = Instant::now();
                        let app = &mut tabs[active_tab].app;
                        // With copy on select, the selection a drag made is copied on release and
                        // stays highlighted. The explicit behavior leaves it for the copy key.
                        let conversation_copy = conversation::release(app, &last_rows, released_at);
                        let prompt_copy = app
                            .apply_prompt_selection_release()
                            .map(|text| (text, "Copying prompt selection…"));
                        if let Some((text, status)) = conversation_copy.or(prompt_copy) {
                            schedule_selection_copy(app, text, status, released_at);
                        }
                    }
                    MouseEventKind::Moved => {
                        // A bare pointer move follows the hover cell only: it starts no selection
                        // or click and leaves the scroll offset alone. The scrollbar and the search
                        // box's navigation buttons read that cell for their hover.
                        set_pointer(
                            &mut tabs[active_tab].app,
                            transcript_rows,
                            Some((mouse.column, mouse.row)),
                        );
                    }
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                        // Scrolling changes the text under the highlight, so a prompt screen
                        // selection ends with the frame that painted it.
                        tabs[active_tab].app.prompt_selection = None;
                        let direction: i8 = if mouse.kind == MouseEventKind::ScrollUp {
                            -1
                        } else {
                            1
                        };
                        // The wheel over the focused card scrolls inside it.
                        let card_scroll =
                            conversation::card_wheel(&mut tabs[active_tab].app, &last_rows, mouse);
                        // The wheel over the autocomplete menu walks its candidates.
                        let over_autocomplete = last_rows
                            .autocomplete
                            .first()
                            .zip(last_rows.autocomplete.last())
                            .is_some_and(|((first, _), (last, _))| {
                                mouse.row >= *first && mouse.row <= last.saturating_add(1)
                            });
                        // The wheel over the `/btw` card scrolls its answer, three rows a notch.
                        let over_side_question = last_rows
                            .side_question
                            .is_some_and(|(first, last)| (first..=last).contains(&mouse.row));
                        if let Some(moved) = card_scroll {
                            changed |= moved;
                        } else if last_rows.sidebar.contains(mouse.column, mouse.row) {
                            // The wheel over the agents sidebar walks the selection while the
                            // sidebar has the keys, and scrolls its list otherwise.
                            let app = &mut tabs[active_tab].app;
                            if app.sidebar_focused && app.agent_view.is_none() {
                                app.move_agent_selection(isize::from(direction));
                            } else if app.sidebar_focused {
                                app.sidebar_preview_scroll_from_bottom = if direction < 0 {
                                    app.sidebar_preview_scroll_from_bottom.saturating_add(3)
                                } else {
                                    app.sidebar_preview_scroll_from_bottom.saturating_sub(3)
                                };
                            } else {
                                app.sidebar_scroll = if direction < 0 {
                                    app.sidebar_scroll.saturating_sub(3)
                                } else {
                                    app.sidebar_scroll.saturating_add(3)
                                };
                            }
                            changed = true;
                        } else if over_side_question {
                            if tabs[active_tab]
                                .app
                                .scroll_side_question(isize::from(direction) * 3)
                            {
                                changed = true;
                            }
                        } else if over_autocomplete {
                            if let Some(menu) = &mut tabs[active_tab].app.prompt_autocomplete_menu {
                                let last = menu.items.len().saturating_sub(1);
                                menu.selected = if direction < 0 {
                                    menu.selected.saturating_sub(1)
                                } else {
                                    (menu.selected + 1).min(last)
                                };
                                changed = true;
                            }
                        } else {
                            match handle_picker_mouse(
                                &mut tabs[active_tab].app,
                                &last_rows.picker,
                                mouse,
                            ) {
                                // The wheel over a picker panel moves its selection one row, through
                                // the selection key the picker already answers.
                                PickerMouseEvent::Key(key) => {
                                    terminal_events.defer(Event::Key(key));
                                }
                                PickerMouseEvent::Handled => {}
                                PickerMouseEvent::Ignored => {
                                    conversation::transcript_wheel(
                                        &mut tabs[active_tab].app,
                                        mouse,
                                    );
                                }
                            }
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }

        let flash_now = Instant::now();
        // A drag held past the transcript's or a card's edge scrolls one row per interval; the
        // loop's existing 50 ms idle tick is the timer, so no busy loop is needed.
        if conversation::tick(&mut tabs[active_tab].app, &last_rows, flash_now) {
            changed = true;
        }
        // The history search runs the edited query once typing has rested.
        if let Some(browser) = &mut tabs[active_tab].app.history_search {
            changed |= browser.tick(flash_now);
        }
        for tab in &mut tabs {
            if tab.app.expire_flash(flash_now) {
                changed = true;
            }
            // A copy-on-select copy queued by this iteration's release goes out now.
            if let Some(copy) = take_due_selection_copy(&mut tab.app, flash_now) {
                tab.app.status = copy.status.to_owned();
                spawn_clipboard_copy(
                    &event_tx,
                    tab.id,
                    copy.text,
                    false,
                    ClipboardCopySource::TranscriptSelection,
                );
                changed = true;
            }
        }
        if conversation::track_scroll(
            &mut tabs[active_tab].app,
            &mut painted_scroll,
            Instant::now(),
        ) {
            changed = true;
        }
        if resize_hold_until.is_some_and(|until| Instant::now() >= until) {
            // The size stopped changing: lay the transcript out at the size the resize ended on.
            resize_hold_until = None;
            changed = true;
        }
        // The open agent page reads what its agent did while the agent works.
        if sync_agent_requests(&mut tabs[active_tab]) {
            changed = true;
        }
        if changed {
            dirty = true;
        }
        if terminal_io.generation() != seen_generation {
            // The terminal was left and re-entered (suspend, external editor), which
            // always follows a terminal event, so the frame is already due. No pointer report
            // arrives while the terminal is gone, so the hover ends with the old generation.
            set_pointer(&mut tabs[active_tab].app, &last_rows.transcript, None);
            dirty = true;
        }
        if dirty && clock.is_due(Instant::now()) {
            tabs[active_tab]
                .app
                .transcript
                .hold_layout_width(resize_hold_until.is_some());
            let generation = terminal_io.generation();
            if generation != seen_generation {
                seen_generation = generation;
                (width, height) = terminal::size().context("read terminal size")?;
                terminal_io.set_clear_on_shrink(preferences::current().clear_on_shrink);
                image_painter.forget();
            }
            let active = &tabs[active_tab];
            let app = &active.app;
            let resume_argv = resume_argv_for_tab(&args, active);
            if let Some(frame_rows) = terminal.draw(
                &terminal_io,
                (width, height),
                |reporter| {
                    let mut sequences =
                        reporter.update(app.program_status(), app.session_name.as_deref());
                    sequences.extend(reporter.update_progress(
                        app.terminal_progress_active(),
                        app.show_terminal_progress,
                    ));
                    sequences.extend(reporter.update_resume(resume_argv.clone()));
                    sequences
                },
                |frame| {
                    let mut rows = draw(app, &tabs, active_tab, frame, image_protocol);
                    if app.history_search.is_none() && tui_plugins::is_popup_open(app) {
                        tui_plugins::draw(app, frame);
                        rows.images.clear();
                    }
                    if let Some(panel) = &app.plugin_panel {
                        let bounds = frame_viewport(app, frame.area());
                        crate::plugin_panel::draw(panel, frame, bounds);
                        rows.images.clear();
                        rows.caret = None;
                    }
                    rows.feedback = crate::feedback::draw(frame, app, active.id, &rows);
                    if app.feedback_focused {
                        rows.caret = None;
                    }
                    if rows.feedback.is_some() {
                        paint_flash_in(frame, app, frame_viewport(app, frame.area()));
                    }
                    if image_protocol == ImageProtocol::Iterm2 {
                        image_protocol::repaint_iterm2_cells(
                            frame,
                            &last_rows.images,
                            &rows.images,
                        );
                    }
                    set_main_screen_caret(frame, terminal_options, &rows);
                    rows
                },
                |rows| {
                    let mut bytes = image_painter.frame(&rows.images);
                    bytes.extend(park_cursor(rows.caret));
                    bytes
                },
            )? {
                last_rows = frame_rows;
                // The sidebar starts the next frame from the row this one scrolled to.
                tabs[active_tab].app.sidebar_scroll = last_rows.sidebar.scroll;
                // The agent page keeps the scroll the frame settled on and where it put each
                // entry; a reveal of the focused entry asks for another frame.
                let mut frame_feedback_changed = tabs[active_tab]
                    .app
                    .adopt_agent_page_frame(last_rows.agent_page.clone());
                // Remember the frame's geometry so input scrolls from the position it painted.
                if history_search::visible(&tabs[active_tab].app).is_none()
                    && !matches!(
                        tabs[active_tab].app.host_picker,
                        Some(hosts::HostPicker::ShowInvitation(_))
                    )
                {
                    let app = &mut tabs[active_tab].app;
                    // The offset can grow when output arrives below a frozen window, and a reveal
                    // or a card toggled in place moves it with the frame. Neither is a scroll by
                    // the reader, so neither activates the scrollbar.
                    frame_feedback_changed |=
                        conversation::after_frame(app, &mut last_rows, &mut painted_scroll);
                    if std::mem::take(&mut app.debug_log_pending) {
                        finish_tui_debug_log(app, width, height);
                        if app.search.is_none() {
                            app.last_transcript_text = TranscriptText::default();
                        }
                        frame_feedback_changed = true;
                    }
                }
                clock.mark(Instant::now());
                dirty = frame_feedback_changed;
            } else {
                dirty = false;
            }
        }
        // Terminal input wakes the loop through its own channel, so an idle loop sleeps until the
        // next thing that changes the screen: a frame deadline, a spinner tick, or an input event.
        let sidebar_timers_active = {
            let active_app = &tabs[active_tab].app;
            (crate::subagent_sidebar_visible(active_app, width)
                || active_app.sidebar_focused
                || active_app.show_team)
                && (active_app.has_active_workflows()
                    || active_app.team_name.is_some()
                    || active_app
                        .subagent_runs
                        .iter()
                        .any(|run| !crate::subagent_run_terminal(run.status)))
        };
        let wake_at = if dirty {
            clock.deadline(Instant::now())
        } else if tabs[active_tab].app.transcript_autoscroll.is_some()
            || tabs[active_tab].app.card_autoscroll.is_some()
        {
            // A drag held still past an edge sends no events, so the tick has to keep scrolling
            // it; sleeping the idle wait would stall the scroll until the pointer moves again.
            Instant::now() + TICK
        } else if widgets::tab_strip::frame_is_animated(&tabs, active_tab) {
            Instant::now() + TICK
        } else if sidebar_timers_active {
            Instant::now() + Duration::from_secs(1)
        } else {
            Instant::now() + IDLE_WAIT
        };
        // A held layout is laid out again once the resize settles, even when nothing else wakes
        // the loop.
        let wake_at = resize_hold_until.map_or(wake_at, |until| wake_at.min(until));
        // A copy-on-select copy goes out immediately after its release, even on an idle loop.
        let wake_at = tabs
            .iter()
            .filter_map(|tab| tab.app.pending_selection_copy.as_ref())
            .map(|copy| copy.due)
            .fold(wake_at, Instant::min);
        // The mascot moves only while the welcome rows are on screen, and the loop wakes just for
        // its next pose rather than ticking.
        let mascot_due =
            widgets::mascot::on_screen(&tabs[active_tab].app, usize::from(width.max(1)))
                .then(|| widgets::mascot::next_pose_at(&tabs[active_tab].app, Instant::now()));
        let wake_at = mascot_due.map_or(wake_at, |due| wake_at.min(due));
        // The history search runs the edited query once typing rests, so the loop wakes for it.
        let wake_at = tabs[active_tab]
            .app
            .history_search
            .as_ref()
            .and_then(history_search::Browser::wake_at)
            .map_or(wake_at, |due| wake_at.min(due));

        tokio::select! {
            _ = time::sleep_until(wake_at.into()) => {
                // The frame deadline can wake the loop every 16 ms during an input
                // burst, so the spinner keeps its own 50 ms cadence.
                let now = Instant::now();
                if sidebar_timers_active || mascot_due.is_some_and(|due| now >= due) {
                    dirty = true;
                }
                if now.saturating_duration_since(last_animation) >= TICK
                    && widgets::tab_strip::frame_is_animated(&tabs, active_tab)
                {
                    last_animation = now;
                    tabs[active_tab].app.spinner_frame =
                        tabs[active_tab].app.spinner_frame.wrapping_add(1);
                    dirty = true;
                }
            }
            Some(()) = terminal_events.notified() => {}
            // A batch that filled up left events queued; take the next batch now
            // instead of sleeping on a channel that is already ready.
            () = std::future::ready(()), if more_worker_events => {}
            event = event_rx.recv() => {
                if let Some((tab_id, event)) = event {
                    sync_clipboard_tab(&mut tabs, active_tab, &mut clipboard_tab_id);
                    if let UiEvent::TabResumed { result, .. } = event {
                        place_loaded_resume(
                            &mut tabs,
                            &mut active_tab,
                            &mut next_tab_id,
                            hosts.primary(),
                            &event_tx,
                            tab_id,
                            *result,
                        );
                    } else if let UiEvent::HostTask(next) = event {
                        host_tasks::receive(tab_id, *next, &mut tabs, &hosts, &event_tx);
                    } else if let UiEvent::RemoteTabReady { result } = event {
                        place_remote_tab(&mut tabs, &mut active_tab, tab_id, *result, &event_tx);
                    } else if let UiEvent::HostDirectory(update) = event {
                        hosts.update_directory(tab_id, *update, &mut tabs);
                    } else if let UiEvent::HostTabOpened { name, path, result } = event {
                        hosts.finish_open((name, path), tab_id, *result, &mut tabs, &mut active_tab, &event_tx);
                    } else if let UiEvent::BranchedTabReady { result, .. } = event {
                        place_branched_tab(
                            &mut tabs,
                            &mut active_tab,
                            &mut next_tab_id,
                            hosts.primary(),
                            &event_tx,
                            tab_id,
                            *result,
                        );
                    } else if let UiEvent::Interaction(request) = event {
                        let is_background_tab =
                            tabs.get(active_tab).is_none_or(|active| active.id != tab_id);
                        if matches!(request.kind(), InteractionKind::HostCoordination { .. }) {
                            host_tasks::coordinate(tab_id, request, &mut tabs, &hosts, &event_tx);
                        } else {
                            dispatch_worker_event_with_notification(
                                &mut tabs,
                                tab_id,
                                UiEvent::Interaction(request),
                                is_background_tab || !terminal_io.is_terminal_focused(),
                                &event_tx,
                            );
                        }
                    } else {
                        let is_background_tab =
                            tabs.get(active_tab).is_none_or(|active| active.id != tab_id);
                        dispatch_worker_event_with_notification(
                            &mut tabs,
                            tab_id,
                            event,
                            is_background_tab || !terminal_io.is_terminal_focused(),
                            &event_tx,
                        );
                    }
                    dirty = true;
                }
            }
        }
    }

    // Restore the user's terminal before waiting for background workers to
    // settle; graceful shutdown may take longer than a single event-loop tick.
    drop(termination_listener);
    // The cached size is the width the last frame was painted at, so the output that follows the
    // closed TUI does not probe the terminal again.
    let exit_width = width;
    drop(terminal_events);
    drop(terminal);
    drop(session);
    // The alternate screen is gone now, so the transcript or resume hint lands in
    // the terminal's main screen and scrollback.
    if let Some(tab) = tabs.get(active_tab) {
        let session_id = tab.session_id.map(|id| id.to_string());
        if tui_mode == preferences::TuiMode::Fullscreen {
            print_fullscreen_exit_output(&tab.app, session_id.as_deref(), exit_width);
            // The transcript option prints history; pi's resume line follows it. The banner and
            // the resume-hint option already carry the resume command.
            if preferences::current().fullscreen_exit_output
                == preferences::FullscreenExitOutput::Transcript
            {
                print_resume_hint(session_id.as_deref());
            }
        } else {
            print_resume_hint(session_id.as_deref());
        }
    }
    for tab in tabs {
        shutdown_tab(tab, &mut event_rx, &mut deferred_events).await;
    }
    // The screen is restored and every tab had its grace window, so leave now instead of dropping
    // the runtime: a sandboxed `!` command runs in a blocking task the runtime cannot cancel, and
    // dropping it would keep the process alive until that command finishes.
    log::logger().flush();
    std::process::exit(0);
}

/// Build a secret-free `argv` suitable for OSC 7577 terminal-managed resume.
fn resume_argv_for_tab(args: &Args, tab: &Tab) -> Option<Vec<String>> {
    let mut argv = vec!["vanora".to_owned()];
    if let Some(agent_dir) = vanora_core::runtime::explicit_agent_dir() {
        argv.push("--agent-dir".to_owned());
        argv.push(agent_dir.to_string_lossy().into_owned());
    }
    if let Some(theme) = args.use_theme.as_deref() {
        argv.push("--use-theme".to_owned());
        argv.push(theme.to_owned());
    }
    if let Some(keybindings) = args.keybindings.as_deref() {
        argv.push("--keybindings".to_owned());
        argv.push(keybindings.to_string_lossy().into_owned());
    }
    if let Some(remote_id) = tab.remote_session_id.as_deref() {
        if args.daemon && tab.host.is_none() {
            argv.push("--daemon".to_owned());
        } else if let Some(host) = tab.host.as_deref().or(args.host.as_deref()) {
            argv.push("--host".to_owned());
            argv.push(host.to_owned());
        } else {
            let server = args.server.as_deref()?;
            argv.push("--server".to_owned());
            argv.push(server.to_owned());
        }
        argv.push("--session".to_owned());
        argv.push(remote_id.to_owned());
        return Some(argv);
    }

    let session_id = tab.session_id?;
    if let Some(tool_dir) = args
        .tool_dir
        .as_deref()
        .or_else(|| tab.local_resources.as_ref().map(|r| r.directory.as_path()))
    {
        argv.push("--tool-dir".to_owned());
        argv.push(tool_dir.to_string_lossy().into_owned());
    }
    if let Some(permission_mode) = args.permission_mode {
        argv.push("--permission-mode".to_owned());
        argv.push(PermissionMode::from(permission_mode).to_string());
    }
    if let Some(preset) = args.permission_preset.as_deref() {
        argv.push("--permissions".to_owned());
        argv.push(preset.to_owned());
    }
    if let Some(sandbox_mode) = args.sandbox_mode.as_deref() {
        argv.push("--sandbox-mode".to_owned());
        argv.push(sandbox_mode.to_owned());
    }
    if let Some(approval_policy) = args.approval_policy {
        argv.push("--approval-policy".to_owned());
        argv.push(approval_policy.to_string());
    }
    if args.auto_review {
        argv.push("--auto-review".to_owned());
    }
    for models in &args.models {
        argv.push("--models".to_owned());
        argv.push(models.clone());
    }
    for plugin in &args.plugins {
        argv.push("--plugin".to_owned());
        argv.push(plugin.to_string_lossy().into_owned());
    }
    if args.trust_project {
        argv.push("--trust-project".to_owned());
    }
    if args.no_plugins {
        argv.push("--no-plugins".to_owned());
    }
    argv.push("--resume".to_owned());
    argv.push(session_id.to_string());
    Some(argv)
}
