//! Terminal frontend for the headless Vanora runtime.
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
use tokio::{sync::mpsc, task::JoinHandle, time};
use unicode_width::UnicodeWidthChar;
use vanora_core::{
    AgentEvent, AgentSession, CancellationToken, ProviderApi, ProviderKind, RunConfig,
    all_providers,
};

#[derive(Debug, Parser)]
#[command(
    name = "vanora-tui",
    version,
    about = "Terminal frontend for the Vanora agent"
)]
struct Args {
    /// Provider to use. Defaults to VANORA_PROVIDER.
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

    /// Resume a session stored under the current project's .vanora directory.
    #[arg(long)]
    resume: Option<vanora_core::SessionId>,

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

#[derive(Clone)]
struct SessionSettings {
    provider: ProviderKind,
    api: Option<ProviderApi>,
    model: String,
    api_key: String,
    base_url: Option<String>,
    google_cloud_project: Option<String>,
    google_cloud_location: Option<String>,
    tool_dir: PathBuf,
    store: vanora_core::SessionStore,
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
    Interrupted,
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

struct Tab {
    id: usize,
    title: String,
    app: App,
    prompt_tx: mpsc::UnboundedSender<String>,
    cancel_tx: tokio::sync::watch::Sender<CancelCommand>,
    worker: Option<JoinHandle<Result<()>>>,
}

impl Tab {
    fn new(
        id: usize,
        session: AgentSession,
        settings: SessionSettings,
        provider: ProviderKind,
        api: Option<ProviderApi>,
        model: String,
        event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
    ) -> Self {
        let session_id = session.session_id().map(|id| id.to_string());
        let app = App::new(provider, api, model, String::new(), session_id);
        let (prompt_tx, prompt_rx) = mpsc::unbounded_channel::<String>();
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(CancelCommand::Idle);
        let worker = tokio::spawn(run_session_worker(
            id, session, settings, prompt_rx, cancel_rx, event_tx,
        ));
        Self {
            id,
            title: format!("Session {id}"),
            app,
            prompt_tx,
            cancel_tx,
            worker: Some(worker),
        }
    }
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
            status: "Enter to send · Ctrl+N new · Ctrl+Tab switch · Ctrl+W close".to_owned(),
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
            AgentEvent::AgentCancelled => {
                self.transcript.push_str("\n[interrupted]\n");
                self.status = "Interrupted · finishing current turn…".to_owned();
                self.follow_output();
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
            UiEvent::Interrupted => {
                self.state = RunState::Editing;
                self.status = "Interrupted · enter another prompt".to_owned();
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
        .or_else(|| env::var("VANORA_PROVIDER").ok())
        .context("select a provider with --provider or VANORA_PROVIDER")?;
    let provider = provider_name.parse::<ProviderKind>()?;
    validate_provider_api(provider, args.api)?;
    let store = vanora_core::SessionStore::project(&args.tool_dir);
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
    let prompt = args.prompt.join(" ");
    let display_api = args.api.or_else(|| {
        all_providers()
            .iter()
            .find(|spec| spec.id == provider.id())
            .and_then(|spec| spec.chat_apis.first().copied())
    });
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<(usize, UiEvent)>();
    let mut tabs = vec![Tab::new(
        1,
        session,
        settings.clone(),
        provider,
        display_api,
        args.model.clone(),
        event_tx.clone(),
    )];
    tabs[0].app.prompt = prompt;
    tabs[0].app.cursor = tabs[0].app.prompt.chars().count();
    let mut active_tab = 0usize;
    let mut next_tab_id = 2usize;
    let mut ticker = time::interval(Duration::from_millis(50));

    loop {
        while let Ok((tab_id, event)) = event_rx.try_recv() {
            if let Some(tab) = tabs.iter_mut().find(|tab| tab.id == tab_id) {
                tab.app.handle_worker_event(event);
            }
        }
        for tab in &mut tabs {
            if tab.worker.as_ref().is_some_and(JoinHandle::is_finished) {
                let task = tab.worker.take().expect("worker checked above");
                match task.await {
                    Ok(Ok(())) => {
                        tab.app.state = RunState::Unavailable;
                        tab.app.status = "Session ended · close this tab to continue".to_owned();
                    }
                    Ok(Err(error)) => {
                        tab.app.transcript.push_str(&format!(
                            "\n[session error] {}\n",
                            sanitize_terminal_text(&format!("{error:#}"))
                        ));
                        tab.app.state = RunState::Unavailable;
                        tab.app.status =
                            "Session unavailable · close this tab to continue".to_owned();
                    }
                    Err(error) => {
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

        let (width, height) = terminal::size().context("read terminal size")?;
        draw(&tabs[active_tab].app, &tabs, active_tab, width, height)?;

        if event::poll(Duration::ZERO).context("poll terminal input")? {
            match event::read().context("read terminal input")? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    let action = handle_key(&mut tabs[active_tab].app, key);
                    match action {
                        Action::Quit => break,
                        Action::Submit(prompt) => {
                            if tabs[active_tab].prompt_tx.send(prompt.clone()).is_ok() {
                                tabs[active_tab].app.transcript.push_str(&format!(
                                    "> {}\n\n",
                                    sanitize_terminal_text(&prompt)
                                ));
                                if tabs[active_tab].title.starts_with("Session ") {
                                    tabs[active_tab].title =
                                        tab_title(&prompt, tabs[active_tab].id);
                                }
                                tabs[active_tab].app.state = RunState::Running;
                                tabs[active_tab].app.status = "Starting agent…".to_owned();
                                tabs[active_tab].app.follow_output();
                                tabs[active_tab].app.prompt.clear();
                                tabs[active_tab].app.cursor = 0;
                            } else {
                                tabs[active_tab].app.state = RunState::Unavailable;
                                tabs[active_tab].app.status =
                                    "Session unavailable · press Esc or q to close".to_owned();
                            }
                        }
                        Action::Cancel => {
                            if tabs[active_tab].cancel_tx.send_replace(CancelCommand::User)
                                != CancelCommand::Shutdown
                            {
                                tabs[active_tab].app.state = RunState::Cancelling;
                                tabs[active_tab].app.status =
                                    "Interrupting current request…".to_owned();
                            }
                        }
                        Action::NewTab => {
                            let session = settings.create_session()?;
                            tabs.push(Tab::new(
                                next_tab_id,
                                session,
                                settings.clone(),
                                provider,
                                display_api,
                                args.model.clone(),
                                event_tx.clone(),
                            ));
                            active_tab = tabs.len() - 1;
                            next_tab_id += 1;
                        }
                        Action::CloseTab => {
                            if tabs.len() == 1 {
                                break;
                            }
                            let tab = tabs.remove(active_tab);
                            shutdown_tab(tab).await;
                            active_tab = active_tab.min(tabs.len() - 1);
                        }
                        Action::NextTab => active_tab = (active_tab + 1) % tabs.len(),
                        Action::PreviousTab => {
                            active_tab = active_tab.checked_sub(1).unwrap_or(tabs.len() - 1)
                        }
                        Action::None => {}
                    }
                }
                Event::Paste(text) if tabs[active_tab].app.state == RunState::Editing => {
                    for ch in text.chars().filter(|ch| !ch.is_control()) {
                        tabs[active_tab].app.insert_char(ch);
                    }
                }
                _ => {}
            }
        }

        tokio::select! {
            _ = ticker.tick() => {}
            event = event_rx.recv() => {
                if let Some((tab_id, event)) = event {
                    if let Some(tab) = tabs.iter_mut().find(|tab| tab.id == tab_id) {
                        tab.app.handle_worker_event(event);
                    }
                }
            }
        }
    }

    for tab in tabs {
        shutdown_tab(tab).await;
    }
    Ok(())
}

fn tab_title(prompt: &str, id: usize) -> String {
    let prompt = sanitize_single_line(prompt);
    let title = prompt.chars().take(18).collect::<String>();
    if title.is_empty() {
        format!("Session {id}")
    } else if prompt.chars().count() > 18 {
        format!("{title}…")
    } else {
        title
    }
}

async fn shutdown_tab(tab: Tab) {
    tab.cancel_tx.send_replace(CancelCommand::Shutdown);
    drop(tab.prompt_tx);
    drop(tab.cancel_tx);
    if let Some(worker) = tab.worker {
        let _ = worker.await;
    }
}

async fn run_session_worker(
    tab_id: usize,
    mut session: AgentSession,
    settings: SessionSettings,
    mut prompt_rx: mpsc::UnboundedReceiver<String>,
    mut cancel_rx: tokio::sync::watch::Receiver<CancelCommand>,
    event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
) -> Result<()> {
    while let Some(prompt) = prompt_rx.recv().await {
        if *cancel_rx.borrow_and_update() == CancelCommand::Shutdown {
            return Ok(());
        }
        let sink_tx = event_tx.clone();
        let mut sink = move |event| {
            sink_tx
                .send((tab_id, UiEvent::Agent(event)))
                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))
        };
        let cancellation = CancellationToken::new();
        let mut prompt_future =
            Box::pin(session.prompt_with_cancel(prompt, &cancellation, &mut sink));
        let mut user_cancelled = false;
        let result = loop {
            tokio::select! {
                result = &mut prompt_future => break Some(result),
                command = cancel_rx.changed() => {
                    let command = if command.is_ok() {
                        *cancel_rx.borrow_and_update()
                    } else {
                        CancelCommand::Shutdown
                    };
                    match command {
                        CancelCommand::User => {
                            cancellation.cancel();
                            user_cancelled = true;
                            break None;
                        }
                        CancelCommand::Shutdown => {
                            cancellation.cancel();
                            return Ok(());
                        }
                        CancelCommand::Idle => {}
                    }
                }
            }
        };
        let outcome = if user_cancelled {
            let _ = prompt_future.as_mut().await;
            PromptOutcome::Interrupted
        } else {
            PromptOutcome::Finished(result.expect("prompt future completed"))
        };
        drop(prompt_future);
        drop(sink);

        match outcome {
            PromptOutcome::Finished(Ok(())) => {
                event_tx
                    .send((
                        tab_id,
                        UiEvent::PromptFinished {
                            error: None,
                            previous_session_id: None,
                            session_id: None,
                        },
                    ))
                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
            }
            PromptOutcome::Finished(Err(error)) => {
                let message = format!("{error:#}");
                let previous_session_id = session.session_id().map(|id| id.to_string());
                let id = reset_session(tab_id, &mut session, &settings, &event_tx)?;
                event_tx
                    .send((
                        tab_id,
                        UiEvent::PromptFinished {
                            error: Some(message),
                            previous_session_id,
                            session_id: id,
                        },
                    ))
                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
            }
            PromptOutcome::Interrupted => {
                event_tx
                    .send((tab_id, UiEvent::Interrupted))
                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
            }
        }
    }
    Ok(())
}

enum PromptOutcome {
    Finished(Result<()>),
    Interrupted,
}

fn reset_session(
    tab_id: usize,
    session: &mut AgentSession,
    settings: &SessionSettings,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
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
            let _ = event_tx.send((
                tab_id,
                UiEvent::SessionUnavailable {
                    message,
                    previous_session_id,
                },
            ));
            Err(error)
        }
    }
}

enum Action {
    None,
    Submit(String),
    Cancel,
    NewTab,
    CloseTab,
    NextTab,
    PreviousTab,
    Quit,
}

fn handle_key(app: &mut App, key: KeyEvent) -> Action {
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        match key.code {
            KeyCode::Tab | KeyCode::PageDown => return Action::NextTab,
            KeyCode::PageUp => return Action::PreviousTab,
            KeyCode::Char('n') => return Action::NewTab,
            KeyCode::Char('w') => return Action::CloseTab,
            _ => {}
        }
    }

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

fn draw(app: &App, tabs: &[Tab], active_tab: usize, width: u16, height: u16) -> Result<()> {
    let mut stdout = io::stdout();
    let safe_width = usize::from(width.max(1));
    let safe_height = height.max(1);
    let output_rows = usize::from(safe_height.saturating_sub(6).max(1));
    let api = app
        .api_label
        .as_deref()
        .map(|api| format!(" · {api}"))
        .unwrap_or_default();
    let header = format!(
        " Vanora · {}{} · {} ",
        app.provider_label, api, app.model_label
    );
    queue!(
        stdout,
        Clear(ClearType::All),
        MoveTo(0, 0),
        Print(clip_width(&header, safe_width))
    )?;
    let tab_strip = tabs
        .iter()
        .enumerate()
        .map(|(index, tab)| {
            if index == active_tab {
                format!("[{}]", tab.title)
            } else {
                format!(" {} ", tab.title)
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    queue!(
        stdout,
        MoveTo(0, 1),
        Print(clip_width(&tab_strip, safe_width)),
        MoveTo(0, 2),
        Print("─".repeat(safe_width))
    )?;

    let lines = wrap_text(&app.transcript, safe_width);
    let end = lines.len().saturating_sub(app.scroll_from_bottom);
    let start = end.saturating_sub(output_rows);
    for (row, line) in lines[start..end].iter().enumerate() {
        if row >= output_rows {
            break;
        }
        queue!(
            stdout,
            MoveTo(0, (row + 3).min(usize::from(u16::MAX)) as u16),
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
                Print(" Ctrl+N new · Ctrl+Tab switch · Ctrl+W close · Esc/q close ")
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
    if let Ok(value) = env::var("VANORA_API_KEY") {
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
