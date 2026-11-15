//! Terminal frontend for the headless Pi runtime.
//!
//! A persistent `AgentSession` lives in a background task. This frontend edits
//! prompts, streams agent events into a scrollable transcript, and keeps the
//! conversation open until the user closes the screen.

use std::{
    env,
    io::{self, Write},
    path::PathBuf,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use clap::Parser;
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute, queue,
    style::Print,
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use pi_core::{AgentEvent, AgentSession, ProviderApi, ProviderKind, RunConfig, all_providers};
use tokio::{sync::mpsc, task::JoinHandle, time};
use unicode_width::UnicodeWidthChar;

#[derive(Debug, Parser)]
#[command(
    name = "pi-tui",
    version,
    about = "Terminal frontend for the Rust Pi agent"
)]
struct Args {
    /// Provider to use. Defaults to PI_PROVIDER.
    #[arg(long)]
    provider: Option<String>,

    /// Provider model ID.
    #[arg(long)]
    model: String,

    /// Provider API base URL.
    #[arg(long)]
    base_url: Option<String>,

    /// Google Cloud project ID for Vertex AI ADC.
    #[arg(long)]
    google_cloud_project: Option<String>,

    /// Google Cloud location for Vertex AI ADC.
    #[arg(long)]
    google_cloud_location: Option<String>,

    /// Native chat API. Required when the selected provider exposes multiple APIs.
    #[arg(long)]
    api: Option<ProviderApi>,

    /// Provider credential. Falls back to the provider-specific environment variables.
    #[arg(long)]
    api_key: Option<String>,

    /// Resume a session stored under the current project's .pi-rust directory.
    #[arg(long)]
    resume: Option<pi_core::SessionId>,

    /// Working directory exposed to file tools and used for shell commands.
    #[arg(long, default_value = ".")]
    tool_dir: PathBuf,

    /// Prefill the prompt editor with this text.
    #[arg(value_name = "PROMPT", num_args = 0..)]
    prompt: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RunState {
    Editing,
    Running,
    Cancelling,
    Unavailable,
}

struct SessionSettings {
    provider: ProviderKind,
    api: Option<ProviderApi>,
    model: String,
    api_key: String,
    base_url: Option<String>,
    google_cloud_project: Option<String>,
    google_cloud_location: Option<String>,
    tool_dir: PathBuf,
    store: pi_core::SessionStore,
}

impl SessionSettings {
    fn run_config(&self) -> RunConfig {
        RunConfig {
            provider: self.provider,
            api: self.api,
            model: self.model.clone(),
            api_key: self.api_key.clone(),
            base_url: self.base_url.clone(),
            google_cloud_project: self.google_cloud_project.clone(),
            google_cloud_location: self.google_cloud_location.clone(),
            tool_dir: self.tool_dir.clone(),
        }
    }

    fn create_session(&self) -> Result<AgentSession> {
        AgentSession::create(self.run_config(), self.store.clone())
    }
}

enum UiEvent {
    Agent(AgentEvent),
    Interrupted {
        previous_session_id: Option<String>,
        session_id: Option<String>,
    },
    PromptFinished {
        error: Option<String>,
        previous_session_id: Option<String>,
        session_id: Option<String>,
    },
    SessionUnavailable {
        message: String,
        previous_session_id: Option<String>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CancelCommand {
    Idle,
    User,
    Shutdown,
}

struct App {
    provider_label: String,
    api_label: Option<String>,
    model_label: String,
    prompt: String,
    cursor: usize,
    transcript: String,
    status: String,
    state: RunState,
    scroll_from_bottom: usize,
}

impl App {
    fn new(
        provider: ProviderKind,
        api: Option<ProviderApi>,
        model: String,
        prompt: String,
        session_id: Option<String>,
    ) -> Self {
        let transcript = session_id.as_deref().map_or_else(String::new, |id| {
            format!("[session id: {}]\n\n", sanitize_terminal_text(id))
        });
        Self {
            provider_label: sanitize_single_line(provider.name()),
            api_label: api.map(|api| api.to_string()),
            model_label: sanitize_terminal_text(&model),
            cursor: prompt.chars().count(),
            prompt,
            transcript,
            status: "Enter to send · Ctrl+C to quit".to_owned(),
            state: RunState::Editing,
            scroll_from_bottom: 0,
        }
    }

    #[allow(unreachable_patterns)]
    fn handle_agent_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::AgentStart => self.status = "Starting agent…".to_owned(),
            AgentEvent::TurnStart { turn } => self.status = format!("Turn {turn} · working…"),
            AgentEvent::TextDelta { text } => {
                self.transcript.push_str(&sanitize_terminal_text(&text));
                self.follow_output();
            }
            AgentEvent::ToolCallStart { name, input, .. } => {
                let input = serde_json::to_string(&input).unwrap_or_else(|_| "{}".to_owned());
                self.transcript.push_str(&format!(
                    "\n[tool call] {} {}\n",
                    sanitize_terminal_text(&name),
                    sanitize_terminal_text(&input)
                ));
                self.status = format!("Running tool: {}", sanitize_terminal_text(&name));
                self.follow_output();
            }
            AgentEvent::ToolCallEnd {
                name,
                content,
                is_error,
                ..
            } => {
                if is_error {
                    self.transcript.push_str(&format!(
                        "[tool error: {}] {}\n",
                        sanitize_terminal_text(&name),
                        sanitize_terminal_text(&content)
                    ));
                    self.follow_output();
                }
                self.status = if is_error {
                    format!("Tool failed: {}", sanitize_terminal_text(&name))
                } else {
                    format!("Tool completed: {}", sanitize_terminal_text(&name))
                };
            }
            AgentEvent::TurnEnd {
                turn, tool_calls, ..
            } => {
                self.status = if tool_calls == 0 {
                    format!("Turn {turn} complete")
                } else {
                    format!("Turn {turn} complete · {tool_calls} tool call(s)")
                };
            }
            AgentEvent::AgentError { message } => {
                self.transcript.push_str(&format!(
                    "\n[agent error] {}\n",
                    sanitize_terminal_text(&message)
                ));
                self.status = "Request failed · recovering session…".to_owned();
                self.follow_output();
            }
            AgentEvent::AgentEnd => {
                if !self.transcript.ends_with('\n') {
                    self.transcript.push('\n');
                }
                self.status = "Response complete".to_owned();
            }
            // Keep this frontend source-compatible as the headless core adds
            // richer structured lifecycle, usage, and reasoning events.
            _ => {}
        }
    }

    fn handle_worker_event(&mut self, event: UiEvent) {
        match event {
            UiEvent::Agent(event) => self.handle_agent_event(event),
            UiEvent::PromptFinished {
                error,
                previous_session_id,
                session_id,
            } => {
                self.prompt.clear();
                self.cursor = 0;
                self.state = RunState::Editing;
                if error.is_some() {
                    if let Some(message) = &error {
                        self.transcript.push_str(&format!(
                            "\n[request failed] {}\n",
                            sanitize_terminal_text(message)
                        ));
                    }
                    self.append_previous_session(previous_session_id);
                }
                if let Some(id) = session_id {
                    self.transcript.push_str(&format!(
                        "\n[session id: {}]\n\n",
                        sanitize_terminal_text(&id)
                    ));
                    self.follow_output();
                }
                self.status = match error {
                    Some(_) => {
                        "Request failed · session restarted; enter another prompt".to_owned()
                    }
                    None => "Completed · enter another prompt".to_owned(),
                };
            }
            UiEvent::Interrupted {
                previous_session_id,
                session_id,
            } => {
                self.prompt.clear();
                self.cursor = 0;
                self.transcript
                    .push_str("\n[interrupted; session restarted]\n");
                self.append_previous_session(previous_session_id);
                if let Some(id) = session_id {
                    self.transcript.push_str(&format!(
                        "[session id: {}]\n\n",
                        sanitize_terminal_text(&id)
                    ));
                }
                self.follow_output();
                self.state = RunState::Editing;
                self.status = "Interrupted · session restarted; enter another prompt".to_owned();
            }
            UiEvent::SessionUnavailable {
                message,
                previous_session_id,
            } => {
                self.transcript.push_str(&format!(
                    "\n[session unavailable] {}\n",
                    sanitize_terminal_text(&message)
                ));
                self.append_previous_session(previous_session_id);
                self.follow_output();
                self.state = RunState::Unavailable;
                self.status = "Session unavailable · press Esc or q to close".to_owned();
            }
        }
    }

    fn follow_output(&mut self) {
        self.scroll_from_bottom = 0;
    }

    fn append_previous_session(&mut self, session_id: Option<String>) {
        if let Some(id) = session_id {
            self.transcript.push_str(&format!(
                "[previous session retained; resume with --resume {}]\n",
                sanitize_terminal_text(&id)
            ));
        }
    }

    fn insert_char(&mut self, ch: char) {
        let byte = self
            .prompt
            .char_indices()
            .nth(self.cursor)
            .map(|(byte, _)| byte)
            .unwrap_or(self.prompt.len());
        self.prompt.insert(byte, ch);
        self.cursor += 1;
    }

    fn delete_before_cursor(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let start = self
            .prompt
            .char_indices()
            .nth(self.cursor - 1)
            .map(|(i, _)| i);
        let end = self
            .prompt
            .char_indices()
            .nth(self.cursor)
            .map(|(i, _)| i)
            .unwrap_or(self.prompt.len());
        if let Some(start) = start {
            self.prompt.replace_range(start..end, "");
            self.cursor -= 1;
        }
    }

    fn delete_at_cursor(&mut self) {
        let start = self.prompt.char_indices().nth(self.cursor).map(|(i, _)| i);
        let end = self
            .prompt
            .char_indices()
            .nth(self.cursor + 1)
            .map(|(i, _)| i)
            .unwrap_or(self.prompt.len());
        if let Some(start) = start {
            self.prompt.replace_range(start..end, "");
        }
    }
}

struct TerminalSession;

impl TerminalSession {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode().context("enable terminal raw mode")?;
        let mut stdout = io::stdout();
        if let Err(error) = execute!(stdout, EnterAlternateScreen, Hide) {
            let _ = terminal::disable_raw_mode();
            return Err(error).context("enter alternate screen");
        }
        Ok(Self)
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let mut stdout = io::stdout();
        let _ = execute!(stdout, Show, LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let provider_name = args
        .provider
        .or_else(|| env::var("PI_PROVIDER").ok())
        .context("select a provider with --provider or PI_PROVIDER")?;
    let provider = provider_name.parse::<ProviderKind>()?;
    validate_provider_api(provider, args.api)?;
    let store = pi_core::SessionStore::project(&args.tool_dir);
    let settings = SessionSettings {
        provider,
        api: args.api,
        model: args.model.clone(),
        api_key: provider_api_key(provider, args.api_key),
        base_url: args.base_url,
        google_cloud_project: args
            .google_cloud_project
            .or_else(|| env::var("GOOGLE_CLOUD_PROJECT").ok())
            .or_else(|| env::var("GCLOUD_PROJECT").ok()),
        google_cloud_location: args
            .google_cloud_location
            .or_else(|| env::var("GOOGLE_CLOUD_LOCATION").ok()),
        tool_dir: args.tool_dir,
        store: store.clone(),
    };
    let _terminal = TerminalSession::enter()?;
    let session = match args.resume {
        Some(id) => AgentSession::resume(settings.run_config(), store.clone(), id)?,
        None => AgentSession::create(settings.run_config(), store.clone())?,
    };
    let session_id = session.session_id().map(|id| id.to_string());
    let prompt = args.prompt.join(" ");
    let display_api = args.api.or_else(|| {
        all_providers()
            .iter()
            .find(|spec| spec.id == provider.id())
            .and_then(|spec| spec.chat_apis.first().copied())
    });
    let mut app = App::new(provider, display_api, args.model, prompt, session_id);
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<UiEvent>();
    let mut events_open = true;
    let (prompt_tx, prompt_rx) = mpsc::unbounded_channel::<String>();
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(CancelCommand::Idle);
    let mut worker = Some(tokio::spawn(run_session_worker(
        session, settings, prompt_rx, cancel_rx, event_tx,
    )));
    let mut ticker = time::interval(Duration::from_millis(50));

    loop {
        while let Ok(event) = event_rx.try_recv() {
            app.handle_worker_event(event);
        }
        if worker.as_ref().is_some_and(JoinHandle::is_finished) {
            events_open = false;
            let task = worker.take().expect("worker checked above");
            match task.await {
                Ok(Ok(())) => {
                    app.state = RunState::Unavailable;
                    app.status = "Session ended · press Esc or q to close".to_owned();
                }
                Ok(Err(error)) => {
                    app.transcript.push_str(&format!(
                        "\n[session error] {}\n",
                        sanitize_terminal_text(&format!("{error:#}"))
                    ));
                    app.state = RunState::Unavailable;
                    app.status = "Session unavailable · press Esc or q to close".to_owned();
                }
                Err(error) => {
                    app.transcript.push_str(&format!(
                        "\n[session task error] {}\n",
                        sanitize_terminal_text(&format!("{error:#}"))
                    ));
                    app.state = RunState::Unavailable;
                    app.status = "Session unavailable · press Esc or q to close".to_owned();
                }
            }
            while let Ok(event) = event_rx.try_recv() {
                app.handle_worker_event(event);
            }
            app.follow_output();
        }

        let (width, height) = terminal::size().context("read terminal size")?;
        draw(&app, width, height)?;

        if event::poll(Duration::ZERO).context("poll terminal input")? {
            match event::read().context("read terminal input")? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    let action = handle_key(&mut app, key);
                    match action {
                        Action::Quit => break,
                        Action::Submit(prompt) => {
                            if prompt_tx.send(prompt.clone()).is_ok() {
                                app.transcript.push_str(&format!(
                                    "> {}\n\n",
                                    sanitize_terminal_text(&prompt)
                                ));
                                app.state = RunState::Running;
                                app.status = "Starting agent…".to_owned();
                                app.follow_output();
                                app.prompt.clear();
                                app.cursor = 0;
                            } else {
                                app.state = RunState::Unavailable;
                                app.status =
                                    "Session unavailable · press Esc or q to close".to_owned();
                            }
                        }
                        Action::Cancel => {
                            if cancel_tx.send_replace(CancelCommand::User)
                                != CancelCommand::Shutdown
                            {
                                app.state = RunState::Cancelling;
                                app.status = "Interrupting current request…".to_owned();
                            }
                        }
                        Action::None => {}
                    }
                }
                Event::Paste(text) if app.state == RunState::Editing => {
                    for ch in text.chars().filter(|ch| !ch.is_control()) {
                        app.insert_char(ch);
                    }
                }
                _ => {}
            }
        }

        tokio::select! {
            _ = ticker.tick() => {}
            event = event_rx.recv(), if events_open => {
                if let Some(event) = event {
                    app.handle_worker_event(event);
                } else {
                    events_open = false;
                    app.state = RunState::Unavailable;
                    app.status = "Session unavailable · press Esc or q to close".to_owned();
                }
            }
        }
    }

    cancel_tx.send_replace(CancelCommand::Shutdown);
    drop(prompt_tx);
    drop(cancel_tx);
    if let Some(task) = worker.take() {
        let _ = task.await;
    }
    Ok(())
}

async fn run_session_worker(
    mut session: AgentSession,
    settings: SessionSettings,
    mut prompt_rx: mpsc::UnboundedReceiver<String>,
    mut cancel_rx: tokio::sync::watch::Receiver<CancelCommand>,
    event_tx: mpsc::UnboundedSender<UiEvent>,
) -> Result<()> {
    while let Some(prompt) = prompt_rx.recv().await {
        let sink_tx = event_tx.clone();
        let mut sink = move |event| {
            sink_tx
                .send(UiEvent::Agent(event))
                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))
        };
        let outcome = tokio::select! {
            result = session.prompt(prompt, &mut sink) => PromptOutcome::Finished(result),
            command = cancel_rx.changed() => PromptOutcome::Cancelled(
                if command.is_ok() { *cancel_rx.borrow() } else { CancelCommand::Shutdown }
            ),
        };
        drop(sink);

        match outcome {
            PromptOutcome::Finished(Ok(())) => {
                event_tx
                    .send(UiEvent::PromptFinished {
                        error: None,
                        previous_session_id: None,
                        session_id: None,
                    })
                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
            }
            PromptOutcome::Finished(Err(error)) => {
                let message = format!("{error:#}");
                let previous_session_id = session.session_id().map(|id| id.to_string());
                let id = reset_session(&mut session, &settings, &event_tx)?;
                event_tx
                    .send(UiEvent::PromptFinished {
                        error: Some(message),
                        previous_session_id,
                        session_id: id,
                    })
                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
            }
            PromptOutcome::Cancelled(CancelCommand::User | CancelCommand::Idle) => {
                let previous_session_id = session.session_id().map(|id| id.to_string());
                let id = reset_session(&mut session, &settings, &event_tx)?;
                event_tx
                    .send(UiEvent::Interrupted {
                        previous_session_id,
                        session_id: id,
                    })
                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
            }
            PromptOutcome::Cancelled(CancelCommand::Shutdown) => return Ok(()),
        }
    }
    Ok(())
}

enum PromptOutcome {
    Finished(Result<()>),
    Cancelled(CancelCommand),
}

fn reset_session(
    session: &mut AgentSession,
    settings: &SessionSettings,
    event_tx: &mpsc::UnboundedSender<UiEvent>,
) -> Result<Option<String>> {
    let previous_session_id = session.session_id().map(|id| id.to_string());
    match settings.create_session() {
        Ok(fresh) => {
            let id = fresh.session_id().map(|id| id.to_string());
            *session = fresh;
            Ok(id)
        }
        Err(error) => {
            let message = format!("{error:#}");
            let _ = event_tx.send(UiEvent::SessionUnavailable {
                message,
                previous_session_id,
            });
            Err(error)
        }
    }
}

enum Action {
    None,
    Submit(String),
    Cancel,
    Quit,
}

fn handle_key(app: &mut App, key: KeyEvent) -> Action {
    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        return match app.state {
            RunState::Running => Action::Cancel,
            RunState::Cancelling => Action::None,
            _ => Action::Quit,
        };
    }

    match app.state {
        RunState::Editing => match key.code {
            KeyCode::Enter => {
                let prompt = app.prompt.trim().to_owned();
                if prompt.is_empty() {
                    app.status = "Enter a prompt before sending".to_owned();
                    Action::None
                } else {
                    Action::Submit(prompt)
                }
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.prompt.clear();
                app.cursor = 0;
                Action::None
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.insert_char(ch);
                Action::None
            }
            KeyCode::Backspace => {
                app.delete_before_cursor();
                Action::None
            }
            KeyCode::Delete => {
                app.delete_at_cursor();
                Action::None
            }
            KeyCode::Left => {
                app.cursor = app.cursor.saturating_sub(1);
                Action::None
            }
            KeyCode::Right => {
                app.cursor = (app.cursor + 1).min(app.prompt.chars().count());
                Action::None
            }
            KeyCode::Home => {
                app.cursor = 0;
                Action::None
            }
            KeyCode::End => {
                app.cursor = app.prompt.chars().count();
                Action::None
            }
            KeyCode::Esc => Action::Quit,
            KeyCode::PageUp => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(5);
                Action::None
            }
            KeyCode::PageDown => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(5);
                Action::None
            }
            _ => Action::None,
        },
        RunState::Running => match key.code {
            KeyCode::Esc => Action::Cancel,
            KeyCode::PageUp => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(5);
                Action::None
            }
            KeyCode::PageDown => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(5);
                Action::None
            }
            _ => Action::None,
        },
        RunState::Cancelling => match key.code {
            KeyCode::Esc | KeyCode::Char('q') => Action::Quit,
            KeyCode::PageUp => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(5);
                Action::None
            }
            KeyCode::PageDown => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(5);
                Action::None
            }
            _ => Action::None,
        },
        RunState::Unavailable => match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => Action::Quit,
            KeyCode::PageUp => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(5);
                Action::None
            }
            KeyCode::PageDown => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(5);
                Action::None
            }
            _ => Action::None,
        },
    }
}

fn draw(app: &App, width: u16, height: u16) -> Result<()> {
    let mut stdout = io::stdout();
    let safe_width = usize::from(width.max(1));
    let safe_height = height.max(1);
    let output_rows = usize::from(safe_height.saturating_sub(5).max(1));
    let api = app
        .api_label
        .as_deref()
        .map(|api| format!(" · {api}"))
        .unwrap_or_default();
    let header = format!(" Pi · {}{} · {} ", app.provider_label, api, app.model_label);
    queue!(
        stdout,
        Clear(ClearType::All),
        MoveTo(0, 0),
        Print(clip_width(&header, safe_width))
    )?;
    queue!(stdout, MoveTo(0, 1), Print("─".repeat(safe_width)))?;

    let lines = wrap_text(&app.transcript, safe_width);
    let end = lines.len().saturating_sub(app.scroll_from_bottom);
    let start = end.saturating_sub(output_rows);
    for (row, line) in lines[start..end].iter().enumerate() {
        if row >= output_rows {
            break;
        }
        queue!(
            stdout,
            MoveTo(0, (row + 2).min(usize::from(u16::MAX)) as u16),
            Print(clip_width(line, safe_width))
        )?;
    }

    let status_row = safe_height.saturating_sub(2);
    queue!(
        stdout,
        MoveTo(0, status_row),
        Clear(ClearType::CurrentLine),
        Print(clip_width(&format!(" {}", app.status), safe_width))
    )?;

    let input_row = safe_height.saturating_sub(1);
    queue!(stdout, MoveTo(0, input_row), Clear(ClearType::CurrentLine))?;
    match app.state {
        RunState::Editing => {
            let label = "> ";
            let input_width = safe_width.saturating_sub(display_width(label)).max(1);
            let input = sanitize_single_line(&app.prompt);
            let (visible, cursor_col) = visible_input(&input, app.cursor, input_width);
            queue!(
                stdout,
                MoveTo(0, input_row),
                Print(label),
                Print(visible),
                MoveTo(
                    display_width(label)
                        .saturating_add(cursor_col)
                        .min(safe_width.saturating_sub(1)) as u16,
                    input_row
                )
            )?;
        }
        _ => {
            queue!(
                stdout,
                MoveTo(0, input_row),
                Print(" Esc/q to close · PgUp/PgDn to scroll ")
            )?;
        }
    }
    stdout.flush().context("draw TUI")
}

fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut wrapped = Vec::new();
    for logical_line in text.split('\n') {
        let mut line = String::new();
        let mut columns = 0usize;
        for ch in logical_line.chars() {
            let char_width = UnicodeWidthChar::width(ch).unwrap_or(0);
            if columns > 0 && columns + char_width > width {
                wrapped.push(std::mem::take(&mut line));
                columns = 0;
            }
            line.push(ch);
            columns += char_width;
        }
        wrapped.push(line);
    }
    wrapped
}

fn visible_input(input: &str, cursor: usize, width: usize) -> (String, usize) {
    let chars = input.chars().collect::<Vec<_>>();
    let cursor = cursor.min(chars.len());
    let mut start = 0usize;
    let mut cursor_width = chars[..cursor]
        .iter()
        .map(|ch| UnicodeWidthChar::width(*ch).unwrap_or(0))
        .sum::<usize>();
    while cursor_width >= width && start < cursor {
        cursor_width =
            cursor_width.saturating_sub(UnicodeWidthChar::width(chars[start]).unwrap_or(0));
        start += 1;
    }
    let mut visible = String::new();
    let mut visible_width = 0usize;
    for ch in chars.into_iter().skip(start) {
        let char_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if visible_width + char_width > width {
            break;
        }
        visible.push(ch);
        visible_width += char_width;
    }
    (visible, cursor_width)
}

fn display_width(text: &str) -> usize {
    text.chars()
        .map(|ch| UnicodeWidthChar::width(ch).unwrap_or(0))
        .sum()
}

fn clip_width(text: &str, width: usize) -> String {
    let mut clipped = String::new();
    let mut columns = 0usize;
    for ch in text.chars() {
        let char_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if columns + char_width > width {
            break;
        }
        clipped.push(ch);
        columns += char_width;
    }
    clipped
}

fn sanitize_terminal_text(text: &str) -> String {
    text.chars()
        .map(|ch| {
            if ch == '\n' || !ch.is_control() {
                ch
            } else {
                '�'
            }
        })
        .collect()
}

fn sanitize_single_line(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

fn provider_api_key(provider: ProviderKind, explicit: Option<String>) -> String {
    if let Some(value) = explicit {
        return value;
    }
    // Use the environment names already declared by the provider catalog.
    // Providers that authenticate through ambient cloud credentials may have
    // no API-key environment names, so an empty key is passed through for the
    // core adapter to validate against the selected API.
    for variable in provider.api_key_env() {
        if let Ok(value) = env::var(variable) {
            return value;
        }
    }
    if let Ok(value) = env::var("PI_API_KEY") {
        return value;
    }
    String::new()
}

fn validate_provider_api(provider: ProviderKind, api: Option<ProviderApi>) -> Result<()> {
    let spec = all_providers()
        .iter()
        .find(|spec| spec.id == provider.id())
        .with_context(|| {
            format!(
                "provider {} is missing from the provider catalog",
                provider.id()
            )
        })?;
    if spec.chat_apis.is_empty() {
        bail!("provider {} does not expose a chat API", provider.id());
    }
    if let Some(api) = api {
        if !spec.chat_apis.contains(&api) {
            bail!(
                "provider {} does not use {api}; choose from {}",
                provider.id(),
                spec.chat_apis
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    } else if spec.chat_apis.len() > 1 {
        bail!(
            "provider {} exposes multiple native chat APIs; select one with --api: {}",
            provider.id(),
            spec.chat_apis
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(())
}
