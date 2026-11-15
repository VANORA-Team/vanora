//! Terminal frontend for the headless Pi runtime.
//!
//! `pi-core` currently exposes one non-persistent run at a time. This frontend
//! edits one prompt, streams that run into a scrollable transcript, and exits
//! after the user closes the screen. A persistent chat UI can be added when the
//! core exposes session state across calls.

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
use pi_core::{AgentEvent, ProviderKind, RunConfig};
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
    Finished,
    Failed,
    Interrupted,
}

struct App {
    provider_label: String,
    model_label: String,
    prompt: String,
    cursor: usize,
    transcript: String,
    status: String,
    state: RunState,
    scroll_from_bottom: usize,
    saw_agent_error: bool,
}

impl App {
    fn new(provider: &ProviderKind, model: String, prompt: String) -> Self {
        Self {
            provider_label: sanitize_single_line(provider.name()),
            model_label: sanitize_terminal_text(&model),
            cursor: prompt.chars().count(),
            prompt,
            transcript: String::new(),
            status: "Enter to send · Ctrl+C to quit".to_owned(),
            state: RunState::Editing,
            scroll_from_bottom: 0,
            saw_agent_error: false,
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
            AgentEvent::TurnEnd { turn, tool_calls } => {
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
                self.status = "Agent failed · press Esc or q to close".to_owned();
                self.state = RunState::Failed;
                self.saw_agent_error = true;
                self.follow_output();
            }
            AgentEvent::AgentEnd => {
                self.status = "Completed · press Esc or q to close".to_owned();
                self.state = RunState::Finished;
            }
            // Keep this frontend source-compatible as the headless core adds
            // richer structured lifecycle, usage, and reasoning events.
            _ => {}
        }
    }

    fn follow_output(&mut self) {
        self.scroll_from_bottom = 0;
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
    let api_key = provider_api_key(provider)?;
    let config = RunConfig {
        provider: provider.clone(),
        api: None,
        model: args.model.clone(),
        api_key,
        base_url: args.base_url,
        tool_dir: args.tool_dir,
    };
    let prompt = args.prompt.join(" ");
    let mut app = App::new(&provider, args.model, prompt);
    let mut config = Some(config);
    let mut event_rx: Option<mpsc::UnboundedReceiver<AgentEvent>> = None;
    let mut run_task: Option<JoinHandle<Result<()>>> = None;
    let mut ticker = time::interval(Duration::from_millis(50));

    let _terminal = TerminalSession::enter()?;
    loop {
        if let (Some(task), Some(receiver)) = (run_task.as_ref(), event_rx.as_mut()) {
            while let Ok(event) = receiver.try_recv() {
                app.handle_agent_event(event);
            }
            if task.is_finished() {
                let task = run_task.take().expect("task checked above");
                event_rx = None;
                if let Err(error) = task.await.context("join agent task")? {
                    if !app.saw_agent_error && app.state != RunState::Interrupted {
                        app.transcript.push_str(&format!(
                            "\n[agent error] {}\n",
                            sanitize_terminal_text(&format!("{error:#}"))
                        ));
                        app.state = RunState::Failed;
                        app.status = "Agent failed · press Esc or q to close".to_owned();
                    }
                }
            }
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
                            if let Some(config) = config.take() {
                                app.transcript =
                                    format!("> {}\n\n", sanitize_terminal_text(&prompt));
                                app.state = RunState::Running;
                                app.status = "Starting agent…".to_owned();
                                app.follow_output();
                                let (sender, receiver) = mpsc::unbounded_channel();
                                event_rx = Some(receiver);
                                run_task = Some(tokio::spawn(async move {
                                    let mut sink = |event| {
                                        sender.send(event).map_err(|_| {
                                            anyhow::anyhow!("TUI event receiver closed")
                                        })
                                    };
                                    pi_core::run(config, prompt, &mut sink).await
                                }));
                            }
                        }
                        Action::Cancel => {
                            if let Some(task) = run_task.take() {
                                task.abort();
                                let _ = task.await;
                            }
                            event_rx = None;
                            app.state = RunState::Interrupted;
                            app.status = "Interrupted · press Esc or q to close".to_owned();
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
            event = async {
                match event_rx.as_mut() {
                    Some(receiver) => receiver.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                if let Some(event) = event {
                    app.handle_agent_event(event);
                }
            }
        }
    }

    if let Some(task) = run_task.take() {
        task.abort();
        let _ = task.await;
    }
    Ok(())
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
        RunState::Finished | RunState::Failed | RunState::Interrupted => match key.code {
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
    let header = format!(" Pi · {} / {} ", app.provider_label, app.model_label);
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

fn provider_api_key(provider: ProviderKind) -> Result<String> {
    // Use the environment names already declared by the provider catalog.
    // Providers that authenticate through ambient cloud credentials may have
    // no API-key environment names, so an empty key is passed through for the
    // core adapter to validate against the selected API.
    for variable in provider.api_key_env() {
        if let Ok(value) = env::var(variable) {
            return Ok(value);
        }
    }
    if let Ok(value) = env::var("PI_API_KEY") {
        return Ok(value);
    }
    if provider.api_key_env().is_empty() {
        return Ok(String::new());
    }
    bail!(
        "set {} or PI_API_KEY for {}",
        provider.api_key_env().join(" or "),
        provider.name()
    )
}
