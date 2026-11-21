//! `/login` command, provider/account pickers, masked API-key input, and the
//! background login worker that talks to `vanora_core`.

use std::{
    collections::BTreeSet,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result, bail};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::text::Line;
use serde_json::Value;
use tokio::sync::mpsc;
use vanora_core::{
    CancellationToken, LoginAuthType, LoginInteraction, LoginNotice, LoginOptions, LoginOutcome,
    LoginPrompt, LoginProviderInfo, ModelRecord, login_auth_types, login_provider_models,
    login_provider_name, login_providers, match_login_provider, perform_login,
};

use super::{
    App, PromptAutocompleteItem, clear_submitted_command, normalize_bracketed_paste,
    prompt_model_autocomplete_item, sanitize_single_line, sanitize_terminal_text, widgets::text,
};

const MAX_NOTICE_LINES: usize = 12;

pub(super) struct LoginUi {
    phase: Phase,
    provider: String,
    worker: Option<LoginWorker>,
}

struct LoginWorker {
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
    events: mpsc::UnboundedReceiver<LoginEvent>,
    inputs: mpsc::UnboundedSender<LoginInput>,
}

enum Phase {
    AuthType {
        options: Vec<AuthOption>,
        selected: usize,
        filter: Option<Vec<&'static str>>,
    },
    Providers {
        auth_type: LoginAuthType,
        items: Vec<LoginProviderInfo>,
        selected: usize,
    },
    Running {
        prompt: Option<ActivePrompt>,
        notices: Vec<String>,
        status: String,
    },
}

struct AuthOption {
    auth_type: LoginAuthType,
    label: String,
    description: String,
}

struct ActivePrompt {
    id: u64,
    prompt: LoginPrompt,
    chars: Vec<char>,
    cursor: usize,
    selected: usize,
}

enum LoginEvent {
    Prompt { id: u64, prompt: LoginPrompt },
    Notice(LoginNotice),
    Finished(Box<LoginCompletion>),
}

struct LoginCompletion {
    outcome: Option<LoginOutcome>,
    models: Vec<ModelRecord>,
    error: Option<String>,
    refresh_error: Option<String>,
}

enum LoginInput {
    Answer { id: u64, value: String },
    Cancelled,
}

/// Parse `/login` and open the first selector. Returns false when `prompt` is
/// not a login command.
pub(super) fn handle_login_command(app: &mut App, prompt: &str) -> bool {
    let Some(parsed) = parse_login_command(prompt) else {
        return false;
    };
    if app.remote_access.is_some() {
        app.status = "Login is available for local tabs".to_owned();
        clear_submitted_command(app, prompt);
        return true;
    }
    if app.login.is_some() {
        app.status = "Finish or cancel the current login first".to_owned();
        clear_submitted_command(app, prompt);
        return true;
    }
    clear_submitted_command(app, prompt);
    match parsed {
        Err(message) => app.status = message,
        Ok(None) => match login_providers(None) {
            Ok(providers) => show_auth_type(app, providers, None),
            Err(error) => {
                app.status = format!(
                    "Could not read stored credentials: {}",
                    sanitize_terminal_text(&format!("{error:#}"))
                );
            }
        },
        Ok(Some(reference)) => {
            let matches = match_login_provider(&reference);
            if matches.is_empty() {
                let available = login_providers(None)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|provider| provider.id)
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>()
                    .join(", ");
                app.status = format!(
                    "Unknown provider {:?}. Providers: {available}",
                    sanitize_single_line(&reference)
                );
            } else if matches.len() == 1 {
                match login_auth_types(matches[0]) {
                    Ok(mut types) if types.len() == 1 => {
                        start_login(app, matches[0], types.remove(0));
                    }
                    Ok(_) => show_auth_type_for(app, Some(matches)),
                    Err(error) => {
                        app.status = sanitize_terminal_text(&format!("{error:#}"));
                    }
                }
            } else {
                show_auth_type_for(app, Some(matches));
            }
        }
    }
    true
}

fn parse_login_command(prompt: &str) -> Option<std::result::Result<Option<String>, String>> {
    let trimmed = prompt.trim();
    let argument = trimmed.strip_prefix("/login")?;
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let argument = argument.trim();
    if argument.is_empty() {
        return Some(Ok(None));
    }
    if argument.split_whitespace().count() > 1 {
        return Some(Err("Use /login or /login <provider>".to_owned()));
    }
    Some(Ok(Some(argument.to_owned())))
}

fn show_auth_type_for(app: &mut App, filter: Option<Vec<&'static str>>) {
    match login_providers(None) {
        Ok(providers) => show_auth_type(app, providers, filter),
        Err(error) => {
            app.status = format!(
                "Could not read stored credentials: {}",
                sanitize_terminal_text(&format!("{error:#}"))
            );
        }
    }
}

fn show_auth_type(
    app: &mut App,
    providers: Vec<LoginProviderInfo>,
    filter: Option<Vec<&'static str>>,
) {
    let providers = providers
        .into_iter()
        .filter(|provider| filter.as_ref().is_none_or(|ids| ids.contains(&provider.id)))
        .collect::<Vec<_>>();
    if providers.is_empty() {
        app.status = "No login providers available".to_owned();
        return;
    }
    let mut options = Vec::new();
    if let Some(provider) = providers
        .iter()
        .find(|provider| provider.auth_type == LoginAuthType::OAuth)
    {
        let label = match filter.as_ref().filter(|ids| ids.len() == 1) {
            Some(_) => provider
                .login_label
                .map(str::to_owned)
                .unwrap_or_else(|| "Sign in with an account".to_owned()),
            None => "Sign in with an account".to_owned(),
        };
        options.push(AuthOption {
            auth_type: LoginAuthType::OAuth,
            label,
            description: provider
                .login_label
                .unwrap_or("Use a provider subscription account")
                .to_owned(),
        });
    }
    if providers
        .iter()
        .any(|provider| provider.auth_type == LoginAuthType::ApiKey)
    {
        options.push(AuthOption {
            auth_type: LoginAuthType::ApiKey,
            label: "Sign in with an API key".to_owned(),
            description: "Store a provider API key in Pi's auth.json".to_owned(),
        });
    }
    if options.is_empty() {
        app.status = "No login methods available".to_owned();
        return;
    }
    if options.len() == 1 {
        let auth_type = options[0].auth_type;
        show_provider_picker(app, auth_type, filter);
        return;
    }
    app.login = Some(LoginUi {
        phase: Phase::AuthType {
            options,
            selected: 0,
            filter,
        },
        provider: String::new(),
        worker: None,
    });
    app.scroll_from_bottom = 0;
    app.status =
        "Select authentication method · ↑/↓ select · Enter confirm · Esc cancel".to_owned();
}

fn show_provider_picker(
    app: &mut App,
    auth_type: LoginAuthType,
    filter: Option<Vec<&'static str>>,
) {
    let items = match login_providers(Some(auth_type)) {
        Ok(providers) => providers
            .into_iter()
            .filter(|provider| filter.as_ref().is_none_or(|ids| ids.contains(&provider.id)))
            .collect::<Vec<_>>(),
        Err(error) => {
            app.status = format!(
                "Could not read stored credentials: {}",
                sanitize_terminal_text(&format!("{error:#}"))
            );
            return;
        }
    };
    if items.is_empty() {
        app.status = "No login providers available".to_owned();
        return;
    }
    if items.len() == 1 {
        let provider = &items[0];
        let id = provider.id;
        let auth_type = provider.auth_type;
        start_login(app, id, auth_type);
        return;
    }
    app.login = Some(LoginUi {
        phase: Phase::Providers {
            auth_type,
            items,
            selected: 0,
        },
        provider: String::new(),
        worker: None,
    });
    app.scroll_from_bottom = 0;
    app.status = format!(
        "Select {} provider · ↑/↓ select · Enter confirm · Esc cancel",
        auth_type_label(auth_type)
    );
}

fn start_login(app: &mut App, provider_id: &'static str, auth_type: LoginAuthType) {
    let name = login_provider_name(provider_id).unwrap_or(provider_id);
    let device_id = if provider_id == "openai" {
        match get_or_create_device_id() {
            Ok(device_id) => Some(device_id),
            Err(error) => {
                app.status = format!(
                    "Could not prepare the OpenAI device ID: {}",
                    sanitize_terminal_text(&format!("{error:#}"))
                );
                return;
            }
        }
    } else {
        None
    };
    let (events_tx, events) = mpsc::unbounded_channel();
    let (inputs, inputs_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let inputs_rx = Arc::new(tokio::sync::Mutex::new(inputs_rx));
    let task = tokio::spawn(run_login_worker(
        provider_id,
        auth_type,
        device_id,
        events_tx,
        inputs_rx,
        cancel.clone(),
    ));
    app.login = Some(LoginUi {
        phase: Phase::Running {
            prompt: None,
            notices: Vec::new(),
            status: "Starting login…".to_owned(),
        },
        provider: name.to_owned(),
        worker: Some(LoginWorker {
            cancel,
            task,
            events,
            inputs,
        }),
    });
    app.cancel_prompt_autocomplete();
    app.scroll_from_bottom = 0;
    app.status = format!("Login: {name} · Esc cancels");
}

async fn run_login_worker(
    provider_id: &'static str,
    auth_type: LoginAuthType,
    device_id: Option<String>,
    events: mpsc::UnboundedSender<LoginEvent>,
    inputs: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<LoginInput>>>,
    cancel: CancellationToken,
) {
    static PROMPT_SEQUENCE: AtomicU64 = AtomicU64::new(1);
    let prompt_events = events.clone();
    let prompt_inputs = inputs.clone();
    let notify_events = events.clone();
    let interaction = LoginInteraction::new(
        cancel,
        move |prompt| {
            let events = prompt_events.clone();
            let inputs = prompt_inputs.clone();
            let id = PROMPT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            async move {
                events
                    .send(LoginEvent::Prompt { id, prompt })
                    .map_err(|_| anyhow::anyhow!("login UI closed"))?;
                let mut inputs = inputs.lock().await;
                loop {
                    match inputs.recv().await {
                        Some(LoginInput::Answer {
                            id: answer_id,
                            value,
                        }) if answer_id == id => return Ok(value),
                        Some(LoginInput::Answer { .. }) => continue,
                        Some(LoginInput::Cancelled) | None => bail!("Login cancelled"),
                    }
                }
            }
        },
        move |notice| {
            let _ = notify_events.send(LoginEvent::Notice(notice));
        },
    );
    let options = LoginOptions {
        device_id,
        open_browser: true,
        ..LoginOptions::default()
    };
    let result = perform_login(provider_id, auth_type, &interaction, &options).await;
    let completion = match result {
        Ok(outcome) => {
            let _ = events.send(LoginEvent::Notice(LoginNotice::progress(
                "Refreshing the authenticated model catalog...",
            )));
            let (models, refresh_error) = match login_provider_models(provider_id).await {
                Ok(models) => (models, None),
                Err(error) => (Vec::new(), Some(format!("{error:#}"))),
            };
            LoginCompletion {
                outcome: Some(outcome),
                models,
                error: None,
                refresh_error,
            }
        }
        Err(error) => LoginCompletion {
            outcome: None,
            models: Vec::new(),
            error: Some(format!("{error:#}")),
            refresh_error: None,
        },
    };
    let _ = events.send(LoginEvent::Finished(Box::new(completion)));
}

/// Drain login events. Called once per TUI loop iteration.
pub(super) fn poll(app: &mut App) {
    let Some(mut login) = app.login.take() else {
        return;
    };
    let mut keep = true;
    if let Some(worker) = login.worker.as_mut() {
        loop {
            match worker.events.try_recv() {
                Ok(LoginEvent::Prompt { id, prompt }) => {
                    if let Phase::Running {
                        prompt: active,
                        status,
                        ..
                    } = &mut login.phase
                    {
                        *active = Some(ActivePrompt::new(id, prompt));
                        *status = "Waiting for input…".to_owned();
                    }
                }
                Ok(LoginEvent::Notice(LoginNotice::ClearPrompt)) => {
                    if let Phase::Running { prompt, .. } = &mut login.phase {
                        *prompt = None;
                    }
                }
                Ok(LoginEvent::Notice(notice)) => {
                    if let Phase::Running { notices, .. } = &mut login.phase {
                        push_notice(notices, notice);
                    }
                }
                Ok(LoginEvent::Finished(completion)) => {
                    keep = false;
                    finish(app, &login.provider, *completion);
                    break;
                }
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    keep = false;
                    finish(
                        app,
                        &login.provider,
                        LoginCompletion {
                            outcome: None,
                            models: Vec::new(),
                            error: Some("login worker stopped unexpectedly".to_owned()),
                            refresh_error: None,
                        },
                    );
                    break;
                }
            }
        }
    }
    if keep {
        app.login = Some(login);
    }
}

fn finish(app: &mut App, provider: &str, completion: LoginCompletion) {
    if let Some(error) = completion.error {
        app.status = format!(
            "Login to {provider} failed: {}",
            sanitize_terminal_text(&error)
        );
        return;
    }
    let Some(outcome) = completion.outcome else {
        app.status = "Login finished without a credential".to_owned();
        return;
    };
    let mut items = completion
        .models
        .iter()
        .map(|model| prompt_model_autocomplete_item(&model.provider, &model.id, Some(&model.name)))
        .collect::<Vec<_>>();
    for item in items.drain(..) {
        if !app
            .model_autocomplete_items
            .iter()
            .any(|candidate| candidate.value == item.value)
        {
            app.model_autocomplete_items.push(item);
        }
    }
    let auth = match outcome.auth_type {
        LoginAuthType::OAuth => "account",
        LoginAuthType::ApiKey => "API key",
    };
    let mut status = format!(
        "Logged in to {} with an {auth} · {} model(s) available",
        outcome.provider_name,
        completion.models.len()
    );
    if let Some(model) = completion.models.first() {
        status.push_str(&format!(" · {}", sanitize_single_line(&model.id)));
    }
    if let Some(error) = completion.refresh_error {
        status.push_str(&format!(
            " · model refresh failed: {}",
            sanitize_terminal_text(&error)
        ));
    }
    app.status = status;
}

fn push_notice(notices: &mut Vec<String>, notice: LoginNotice) {
    let text = match notice {
        LoginNotice::Info { message, links } => {
            let mut text = message;
            for link in links {
                text.push_str("\n  ");
                if let Some(label) = link.label {
                    text.push_str(&label);
                    text.push_str(": ");
                }
                text.push_str(&link.url);
            }
            text
        }
        LoginNotice::AuthUrl { url, instructions } => {
            let mut text = format!("Open this URL to sign in:\n  {url}");
            if let Some(instructions) = instructions {
                text.push('\n');
                text.push_str(&instructions);
            }
            text
        }
        LoginNotice::DeviceCode {
            user_code,
            verification_uri,
            expires_in_seconds,
        } => {
            let mut text = format!(
                "Open {verification_uri} and enter code: {user_code}\nWaiting for authentication…"
            );
            if let Some(seconds) = expires_in_seconds {
                text.push_str(&format!(" (expires in {})", format_duration(seconds)));
            }
            text
        }
        LoginNotice::Progress(message) => message,
        LoginNotice::ClearPrompt => return,
    };
    for line in text.lines() {
        notices.push(sanitize_terminal_text(line));
    }
    if notices.len() > MAX_NOTICE_LINES {
        let excess = notices.len() - MAX_NOTICE_LINES;
        notices.drain(..excess);
    }
}

fn format_duration(seconds: u64) -> String {
    if seconds >= 60 {
        format!("{}m", seconds / 60)
    } else {
        format!("{seconds}s")
    }
}

impl ActivePrompt {
    fn new(id: u64, prompt: LoginPrompt) -> Self {
        Self {
            id,
            prompt,
            chars: Vec::new(),
            cursor: 0,
            selected: 0,
        }
    }

    fn value(&self) -> String {
        self.chars.iter().collect()
    }

    fn is_secret(&self) -> bool {
        let LoginPrompt::Secret { .. } = &self.prompt else {
            return false;
        };
        true
    }

    fn insert(&mut self, ch: char) {
        self.chars.insert(self.cursor, ch);
        self.cursor += 1;
    }

    fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.chars.remove(self.cursor);
        }
    }

    fn delete(&mut self) {
        if self.cursor < self.chars.len() {
            self.chars.remove(self.cursor);
        }
    }

    fn move_left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    fn move_right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.chars.len());
    }
}

fn accepts_text(ch: char, modifiers: KeyModifiers) -> bool {
    if ch.is_control() {
        return false;
    }
    if modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
        return false;
    }
    true
}

fn empty_input_cancels(prompt: &LoginPrompt) -> bool {
    match prompt {
        LoginPrompt::Secret { .. } | LoginPrompt::ManualCode { .. } => true,
        LoginPrompt::Text { .. } | LoginPrompt::Select { .. } => false,
    }
}

/// Route a bracketed paste into the active login text prompt. Picker phases and
/// select prompts have no text field, so the paste is ignored there.
pub(super) fn handle_paste(app: &mut App, text: &str) -> bool {
    let Some(login) = app.login.as_mut() else {
        return false;
    };
    let Phase::Running {
        prompt: Some(active),
        ..
    } = &mut login.phase
    else {
        return false;
    };
    if matches!(active.prompt, LoginPrompt::Select { .. }) {
        return false;
    }
    let text = normalize_bracketed_paste(text);
    for character in text
        .chars()
        .filter(|character| accepts_text(*character, KeyModifiers::NONE))
    {
        active.insert(character);
    }
    true
}

pub(super) fn handle_key(app: &mut App, key: KeyEvent) -> bool {
    // Ctrl+C belongs to the app: the login panel must not make the exit gesture unreachable.
    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        return false;
    }
    let Some(mut login) = app.login.take() else {
        return false;
    };
    let worker_inputs = login.worker.as_ref().map(|worker| worker.inputs.clone());
    let worker_cancel = login
        .worker
        .as_ref()
        .map(|worker| (worker.cancel.clone(), worker.task.abort_handle()));
    let mut keep = true;
    match &mut login.phase {
        Phase::AuthType {
            options,
            selected,
            filter,
        } => match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                *selected = selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                *selected = (*selected + 1).min(options.len().saturating_sub(1));
            }
            KeyCode::Home => *selected = 0,
            KeyCode::End => *selected = options.len().saturating_sub(1),
            KeyCode::Enter => {
                if let Some(option) = options.get(*selected) {
                    let auth_type = option.auth_type;
                    let filter = filter.clone();
                    show_provider_picker(app, auth_type, filter);
                    return true;
                }
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                keep = false;
                app.status = "Login cancelled".to_owned();
            }
            _ => {}
        },
        Phase::Providers {
            items, selected, ..
        } => match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                *selected = selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                *selected = (*selected + 1).min(items.len().saturating_sub(1));
            }
            KeyCode::Home => *selected = 0,
            KeyCode::End => *selected = items.len().saturating_sub(1),
            KeyCode::Enter => {
                if let Some(item) = items.get(*selected) {
                    let provider_id = item.id;
                    let item_auth = item.auth_type;
                    start_login(app, provider_id, item_auth);
                    return true;
                }
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                keep = false;
                app.status = "Login cancelled".to_owned();
            }
            _ => {}
        },
        Phase::Running { prompt, .. } => {
            if key.code == KeyCode::Esc
                || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
            {
                cancel_login(app, worker_inputs.as_ref(), worker_cancel.as_ref());
                return true;
            }
            if let Some(active) = prompt.as_mut() {
                match &active.prompt {
                    LoginPrompt::Select { options, .. } => match key.code {
                        KeyCode::Up | KeyCode::Char('k') => {
                            active.selected = active.selected.saturating_sub(1);
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            active.selected =
                                (active.selected + 1).min(options.len().saturating_sub(1));
                        }
                        KeyCode::Home => active.selected = 0,
                        KeyCode::End => active.selected = options.len().saturating_sub(1),
                        KeyCode::Enter => {
                            let answer =
                                options.get(active.selected).map(|option| option.id.clone());
                            if let Some(answer) = answer
                                && send_answer(app, worker_inputs.as_ref(), active.id, answer)
                                && let Phase::Running { prompt, status, .. } = &mut login.phase
                            {
                                *prompt = None;
                                *status = "Waiting for login to finish…".to_owned();
                            }
                        }
                        _ => {}
                    },
                    _ => match key.code {
                        KeyCode::Enter => {
                            let value = active.value();
                            if value.trim().is_empty() && empty_input_cancels(&active.prompt) {
                                cancel_login(app, worker_inputs.as_ref(), worker_cancel.as_ref());
                                return true;
                            }
                            if send_answer(app, worker_inputs.as_ref(), active.id, value)
                                && let Phase::Running { prompt, status, .. } = &mut login.phase
                            {
                                *prompt = None;
                                *status = "Waiting for login to finish…".to_owned();
                            }
                        }
                        KeyCode::Backspace => active.backspace(),
                        KeyCode::Delete => active.delete(),
                        KeyCode::Left => active.move_left(),
                        KeyCode::Right => active.move_right(),
                        KeyCode::Home => active.cursor = 0,
                        KeyCode::End => active.cursor = active.chars.len(),
                        KeyCode::Char(ch) if accepts_text(ch, key.modifiers) => {
                            active.insert(ch);
                        }
                        _ => {}
                    },
                }
            }
        }
    }
    if keep {
        app.login = Some(login);
    }
    true
}

fn cancel_login(
    app: &mut App,
    inputs: Option<&mpsc::UnboundedSender<LoginInput>>,
    worker: Option<&(CancellationToken, tokio::task::AbortHandle)>,
) {
    if let Some(inputs) = inputs {
        let _ = inputs.send(LoginInput::Cancelled);
    }
    if let Some((cancel, task)) = worker {
        cancel.cancel();
        task.abort();
    }
    app.status = "Login cancelled".to_owned();
}

fn send_answer(
    app: &mut App,
    inputs: Option<&mpsc::UnboundedSender<LoginInput>>,
    id: u64,
    answer: String,
) -> bool {
    let Some(inputs) = inputs else {
        app.status = "Login worker is unavailable".to_owned();
        return false;
    };
    if inputs
        .send(LoginInput::Answer { id, value: answer })
        .is_err()
    {
        app.status = "Login worker is unavailable".to_owned();
        return false;
    }
    true
}

impl LoginUi {
    /// Every input `render_panel` reads, folded so the dock row cache can key on it.
    ///
    /// The login panel used to bypass that cache because its state changed without a frame key to
    /// compare. A change this fingerprint misses would leave a stale panel on screen, so it covers
    /// the whole phase state rather than the rows' text.
    pub(super) fn panel_fingerprint(&self) -> u64 {
        let mut hash = fold_str(crate::FINGERPRINT_OFFSET, &self.provider);
        match &self.phase {
            Phase::AuthType {
                options, selected, ..
            } => {
                hash = fold_len(hash, 0);
                hash = fold_len(hash, *selected);
                for option in options {
                    hash = fold_str(hash, &option.label);
                    hash = fold_str(hash, &option.description);
                }
            }
            Phase::Providers {
                auth_type,
                items,
                selected,
            } => {
                hash = fold_len(hash, 1);
                hash = fold_str(hash, auth_type_label(*auth_type));
                hash = fold_len(hash, *selected);
                for item in items {
                    hash = fold_str(hash, item.name);
                    hash = fold_str(hash, &status_label(item));
                }
            }
            Phase::Running {
                prompt,
                notices,
                status,
            } => {
                hash = fold_len(hash, 2);
                for notice in notices {
                    hash = fold_str(hash, notice);
                }
                hash = fold_str(hash, status);
                match prompt {
                    Some(active) => {
                        hash = fold_len(hash, active.selected);
                        hash = fold_str(hash, active.prompt.message());
                        match &active.prompt {
                            LoginPrompt::Select { options, .. } => {
                                for option in options {
                                    hash = fold_str(hash, &option.label);
                                }
                            }
                            _ => {
                                hash = fold_len(hash, active.chars.len());
                                for character in &active.chars {
                                    hash = fold_len(hash, *character as usize);
                                }
                                hash = fold_str(
                                    hash,
                                    prompt_placeholder(&active.prompt).unwrap_or_default(),
                                );
                            }
                        }
                    }
                    None => hash = fold_len(hash, usize::MAX),
                }
            }
        }
        hash
    }
}

fn fold_str(hash: u64, value: &str) -> u64 {
    crate::fingerprint_bytes(crate::fingerprint_len(hash, value.len()), value.as_bytes())
}

fn fold_len(hash: u64, value: usize) -> u64 {
    crate::fingerprint_len(hash, value)
}

/// The login panel rows: every phase opens on the blank row its leading newline painted, and the
/// trailing newline of its last row leaves one empty row at the end.
pub(super) fn render_panel(app: &App) -> Option<Vec<Line<'static>>> {
    let login = app.login.as_ref()?;
    let mut lines = vec![text::line(Vec::new())];
    match &login.phase {
        Phase::AuthType {
            options, selected, ..
        } => {
            lines.push(accent_row("── Login ──"));
            for (index, option) in options.iter().enumerate() {
                let marker = if index == *selected { "›" } else { " " };
                let row = format!("{marker} {}", option.label);
                lines.push(if index == *selected {
                    text_row(row)
                } else {
                    muted_row(row)
                });
                lines.push(muted_row(format!("    {}", option.description)));
            }
        }
        Phase::Providers {
            auth_type,
            items,
            selected,
        } => {
            lines.push(accent_row(format!(
                "── Login · {} ──",
                auth_type_label(*auth_type)
            )));
            const VISIBLE: usize = 10;
            let start = selected
                .saturating_sub(VISIBLE / 2)
                .min(items.len().saturating_sub(VISIBLE));
            for (index, item) in items.iter().enumerate().skip(start).take(VISIBLE) {
                let marker = if index == *selected { "›" } else { " " };
                let row = format!("{marker} {} · {}", item.name, status_label(item));
                lines.push(if index == *selected {
                    text_row(row)
                } else {
                    muted_row(row)
                });
            }
            if items.len() > VISIBLE {
                lines.push(muted_row(format!("  ({}/{})", selected + 1, items.len())));
            }
        }
        Phase::Running {
            prompt,
            notices,
            status,
        } => {
            lines.push(accent_row(format!(
                "── Login · {} ──",
                sanitize_single_line(&login.provider)
            )));
            for notice in notices {
                lines.push(muted_row(notice.as_str()));
            }
            lines.push(muted_row(status.as_str()));
            if let Some(active) = prompt {
                lines.push(text_row(active.prompt.message()));
                match &active.prompt {
                    LoginPrompt::Select { options, .. } => {
                        for (index, option) in options.iter().enumerate() {
                            let marker = if index == active.selected { "›" } else { " " };
                            let row = format!("{marker} {}", option.label);
                            lines.push(if index == active.selected {
                                text_row(row)
                            } else {
                                muted_row(row)
                            });
                        }
                    }
                    _ => {
                        let value = active.value();
                        let shown = if active.is_secret() {
                            "•".repeat(value.chars().count())
                        } else {
                            sanitize_single_line(&value)
                        };
                        let placeholder = prompt_placeholder(&active.prompt);
                        if shown.is_empty()
                            && let Some(placeholder) = placeholder
                        {
                            lines.push(muted_row(format!("  {placeholder}")));
                        }
                        lines.push(text_row(format!("  {shown}█")));
                    }
                }
            }
        }
    }
    lines.push(text::line(Vec::new()));
    Some(lines)
}

/// A login panel header row in the theme's accent colour.
fn accent_row(title: impl Into<String>) -> Line<'static> {
    text::line(vec![text::span(super::theme::fg("accent"), title.into())])
}

/// A login panel row in the theme's text colour.
fn text_row(content: impl Into<String>) -> Line<'static> {
    text::line(vec![text::span(super::theme::fg("text"), content.into())])
}

/// A login panel row in the theme's muted foreground.
fn muted_row(content: impl Into<String>) -> Line<'static> {
    text::line(vec![text::span(super::theme::fg("muted"), content.into())])
}

fn prompt_placeholder(prompt: &LoginPrompt) -> Option<&str> {
    match prompt {
        LoginPrompt::Secret { placeholder, .. }
        | LoginPrompt::Text { placeholder, .. }
        | LoginPrompt::ManualCode { placeholder, .. } => placeholder.as_deref(),
        LoginPrompt::Select { .. } => None,
    }
}

fn auth_type_label(auth_type: LoginAuthType) -> &'static str {
    match auth_type {
        LoginAuthType::OAuth => "account",
        LoginAuthType::ApiKey => "API key",
    }
}

fn status_label(provider: &LoginProviderInfo) -> String {
    match &provider.status {
        Some(status) => match status.auth_type {
            LoginAuthType::OAuth if status.source == "stored credential" => {
                "signed in (OAuth)".to_owned()
            }
            LoginAuthType::ApiKey if status.source == "stored credential" => {
                "signed in (API key)".to_owned()
            }
            _ => format!("API key · {}", sanitize_single_line(&status.source)),
        },
        None => "not signed in".to_owned(),
    }
}

pub(super) fn provider_argument_suggestions(prefix: &str) -> Vec<PromptAutocompleteItem> {
    let providers = login_providers(None).unwrap_or_default();
    let mut seen = BTreeSet::new();
    let items = providers
        .into_iter()
        .filter(|provider| seen.insert(provider.id))
        .map(|provider| PromptAutocompleteItem {
            value: provider.id.to_owned(),
            label: provider.id.to_owned(),
            description: format!("{} · {}", provider.name, status_label(&provider)),
            is_directory: false,
        })
        .collect::<Vec<_>>();
    super::rank_prompt_autocomplete_items(prefix, items)
}

fn get_or_create_device_id() -> Result<String> {
    get_or_create_device_id_at(&settings_path()?)
}

fn get_or_create_device_id_at(path: &std::path::Path) -> Result<String> {
    let mut data = match std::fs::read_to_string(path) {
        Ok(contents) => {
            let contents = contents.strip_prefix('\u{feff}').unwrap_or(&contents);
            let contents = vanora_core::strip_json_comments(contents);
            serde_json::from_str::<Value>(&contents)
                .with_context(|| format!("parse {}", path.display()))?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Value::Object(serde_json::Map::new())
        }
        Err(error) => {
            return Err(error).with_context(|| format!("read {}", path.display()));
        }
    };
    anyhow::ensure!(
        data.is_object(),
        "{} must contain a JSON object",
        path.display()
    );
    if let Some(device_id) = data
        .get("deviceId")
        .and_then(Value::as_str)
        .filter(|value| uuid::Uuid::parse_str(value).is_ok())
    {
        return Ok(device_id.to_owned());
    }
    let device_id = uuid::Uuid::new_v4().to_string();
    data.as_object_mut()
        .expect("settings object was checked above")
        .insert("deviceId".to_owned(), Value::String(device_id.clone()));
    write_settings(path, &data)?;
    Ok(device_id)
}

fn settings_path() -> Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .context("cannot locate ~/.vanora/settings.json: HOME is unset")?;
    Ok(PathBuf::from(home).join(".vanora").join("settings.json"))
}

fn write_settings(path: &std::path::Path, data: &Value) -> Result<()> {
    let parent = path
        .parent()
        .context("~/.vanora/settings.json has no parent directory")?;
    std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let serialized = serde_json::to_vec_pretty(data).context("serialize settings")?;
    let temporary = parent.join(format!(
        ".settings.json.vanora-{}-{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temporary)
        .with_context(|| format!("create {}", temporary.display()))?;
    use std::io::Write as _;
    file.write_all(&serialized)
        .and_then(|()| file.sync_all())
        .with_context(|| format!("write {}", temporary.display()))?;
    drop(file);
    std::fs::rename(&temporary, path).with_context(|| format!("replace {}", path.display()))?;
    Ok(())
}

/// Opens a login panel with a fixed set of auth options, so a test can cover the panel without
/// reading the stored credentials of the machine it runs on.
#[cfg(test)]
pub(super) fn open_test_auth_type_panel(app: &mut App) {
    app.login = Some(LoginUi {
        phase: Phase::AuthType {
            options: vec![
                AuthOption {
                    auth_type: LoginAuthType::OAuth,
                    label: "Sign in with an account".to_owned(),
                    description: "Use a provider subscription account".to_owned(),
                },
                AuthOption {
                    auth_type: LoginAuthType::ApiKey,
                    label: "Sign in with an API key".to_owned(),
                    description: "Store a provider API key in the auth store".to_owned(),
                },
                AuthOption {
                    auth_type: LoginAuthType::ApiKey,
                    label: "Sign in with a device code".to_owned(),
                    description: "Finish the login in a browser".to_owned(),
                },
            ],
            selected: 1,
            filter: None,
        },
        provider: String::new(),
        worker: None,
    });
}

#[cfg(test)]
mod tests {
    use std::sync::Once;

    use super::*;
    use crate::{
        widgets::{equivalence, text},
        wrap_text,
    };

    // One shared initializer: a second `Once` that picks a different palette wins the race
    // against the other test modules and leaves colour assertions reading the wrong theme.
    fn init_theme() {
        crate::widgets::init_test_theme();
    }

    #[test]
    fn parses_login_arguments() {
        assert!(matches!(parse_login_command("/login"), Some(Ok(None))));
        assert_eq!(
            parse_login_command("/login openai"),
            Some(Ok(Some("openai".to_owned())))
        );
        assert_eq!(
            parse_login_command("  /login   anthropic  "),
            Some(Ok(Some("anthropic".to_owned())))
        );
        assert!(parse_login_command("/loginx").is_none());
        assert!(parse_login_command("login").is_none());
        assert_eq!(
            parse_login_command("/login openai extra"),
            Some(Err("Use /login or /login <provider>".to_owned()))
        );
    }

    #[test]
    fn secret_prompt_masking_does_not_reveal_the_value() {
        let active = ActivePrompt::new(
            1,
            LoginPrompt::Secret {
                message: "Enter key".to_owned(),
                placeholder: None,
            },
        );
        let value = "sk-super-secret";
        let masked = "•".repeat(value.chars().count());
        assert!(!masked.contains("sk-"));
        assert_eq!(masked.chars().count(), value.chars().count());
        assert!(active.is_secret());
    }

    #[test]
    fn running_secret_prompt_renders_bullets_not_the_key() {
        init_theme();
        let mut app = App::new("OpenAI", None, "gpt", String::new(), None);
        app.login = Some(LoginUi {
            phase: Phase::Running {
                prompt: Some(ActivePrompt {
                    id: 1,
                    prompt: LoginPrompt::Secret {
                        message: "Enter OpenAI API key".to_owned(),
                        placeholder: None,
                    },
                    chars: "sk-super-secret".chars().collect(),
                    cursor: 15,
                    selected: 0,
                }),
                notices: Vec::new(),
                status: "Waiting for input…".to_owned(),
            },
            provider: "OpenAI".to_owned(),
            worker: None,
        });
        let panel = text::to_ansi(&render_panel(&app).expect("running login has a panel"));
        assert!(!panel.contains("sk-super-secret"));
        assert!(panel.contains("•••••••••••••••"));
        assert!(panel.contains("Enter OpenAI API key"));
    }

    #[test]
    fn provider_argument_suggestions_list_builtin_login_providers() {
        let items = super::provider_argument_suggestions("");
        assert!(items.iter().any(|item| item.value == "anthropic"));
        assert!(items.iter().any(|item| item.value == "openai-codex"));
        assert!(items.iter().any(|item| item.value == "radius"));
    }

    #[test]
    fn provider_status_label_reports_oauth_and_environment_sources() {
        let provider = LoginProviderInfo {
            id: "anthropic",
            name: "Anthropic",
            auth_type: LoginAuthType::OAuth,
            status: Some(vanora_core::LoginCredentialStatus {
                auth_type: LoginAuthType::OAuth,
                source: "stored credential".to_owned(),
            }),
            subscription: true,
            login_label: None,
        };
        assert_eq!(status_label(&provider), "signed in (OAuth)");
        let provider = LoginProviderInfo {
            status: Some(vanora_core::LoginCredentialStatus {
                auth_type: LoginAuthType::ApiKey,
                source: "OPENAI_API_KEY".to_owned(),
            }),
            ..provider
        };
        assert_eq!(status_label(&provider), "API key · OPENAI_API_KEY");
    }

    #[test]
    fn only_secret_and_manual_code_prompts_cancel_on_empty_input() {
        assert!(empty_input_cancels(&LoginPrompt::secret("key")));
        assert!(empty_input_cancels(&LoginPrompt::ManualCode {
            message: "code".to_owned(),
            placeholder: None,
        }));
        assert!(!empty_input_cancels(&LoginPrompt::text("optional")));
    }

    #[test]
    fn auth_type_and_provider_pickers_transition_and_cancel() {
        init_theme();
        let mut app = App::new("OpenAI", None, "gpt", String::new(), None);
        show_auth_type(
            &mut app,
            login_providers(None).expect("list providers"),
            None,
        );
        assert!(matches!(
            app.login.as_ref().map(|login| &login.phase),
            Some(Phase::AuthType { .. })
        ));
        assert!(handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
        ));
        assert!(matches!(
            app.login.as_ref().map(|login| &login.phase),
            Some(Phase::Providers {
                auth_type: LoginAuthType::OAuth,
                ..
            })
        ));
        assert!(handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)
        ));
        assert!(app.login.is_none());
        assert_eq!(app.status, "Login cancelled");
    }

    #[test]
    fn device_id_is_created_once_and_preserves_other_settings() {
        let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("login-ui-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&directory).expect("create test directory");
        let path = directory.join("settings.json");
        std::fs::write(
            &path,
            "{\n// comment\n\"defaultProvider\": \"anthropic\",\n\"compaction\": {\"enabled\": false}\n}",
        )
        .expect("write settings");
        let first = get_or_create_device_id_at(&path).expect("create device id");
        assert!(uuid::Uuid::parse_str(&first).is_ok());
        let data: Value = serde_json::from_slice(&std::fs::read(&path).expect("read settings"))
            .expect("parse settings");
        assert_eq!(data["deviceId"], first);
        assert_eq!(data["defaultProvider"], "anthropic");
        assert_eq!(data["compaction"]["enabled"], false);
        let second = get_or_create_device_id_at(&path).expect("reuse device id");
        assert_eq!(first, second);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn bracketed_paste_enters_the_active_login_prompt_only() {
        let mut app = App::new("OpenAI", None, "gpt", String::new(), None);
        assert!(!handle_paste(&mut app, "ignored"));
        app.login = Some(LoginUi {
            phase: Phase::Running {
                prompt: Some(ActivePrompt::new(1, LoginPrompt::text("Workspace"))),
                notices: Vec::new(),
                status: String::new(),
            },
            provider: "OpenAI".to_owned(),
            worker: None,
        });
        assert!(handle_paste(&mut app, "company\r\nghe.com"));
        let Some(LoginUi {
            phase:
                Phase::Running {
                    prompt: Some(active),
                    ..
                },
            ..
        }) = &app.login
        else {
            panic!("login prompt should remain active")
        };
        assert_eq!(active.value(), "companyghe.com");

        if let Some(LoginUi {
            phase: Phase::Running { prompt, .. },
            ..
        }) = app.login.as_mut()
        {
            *prompt = Some(ActivePrompt::new(
                2,
                LoginPrompt::Select {
                    message: "Choose".to_owned(),
                    options: Vec::new(),
                },
            ));
        }
        assert!(!handle_paste(&mut app, "ignored"));
    }

    #[test]
    fn text_editing_handles_insert_delete_and_cursor() {
        let mut active = ActivePrompt::new(1, LoginPrompt::text("domain"));
        for ch in "company.ghe.com".chars() {
            active.insert(ch);
        }
        assert_eq!(active.value(), "company.ghe.com");
        active.cursor = 0;
        active.delete();
        assert_eq!(active.value(), "ompany.ghe.com");
        active.cursor = active.chars.len();
        active.backspace();
        assert_eq!(active.value(), "ompany.ghe.co");
    }

    /// The widths the login oracle compares at.
    const PANEL_WIDTHS: [usize; 3] = [40, 80, 120];

    /// The provider names the paging fixture lists.
    const PROVIDER_NAMES: [&str; 12] = [
        "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india",
        "juliet", "kilo", "lima",
    ];

    /// The ANSI predecessor of [`super::render_panel`], frozen beside the oracle that compares
    /// against it.
    fn legacy_render_panel(app: &App) -> Option<String> {
        let login = app.login.as_ref()?;
        let mut text = String::new();
        match &login.phase {
            Phase::AuthType {
                options, selected, ..
            } => {
                text.push_str(&crate::theme::foreground("accent", "\n── Login ──\n"));
                for (index, option) in options.iter().enumerate() {
                    let marker = if index == *selected { "›" } else { " " };
                    let line = format!("{marker} {}", option.label);
                    if index == *selected {
                        text.push_str(&crate::theme::foreground("text", &line));
                    } else {
                        text.push_str(&crate::theme::foreground("muted", &line));
                    }
                    text.push('\n');
                    text.push_str(&crate::theme::foreground(
                        "muted",
                        &format!("    {}", option.description),
                    ));
                    text.push('\n');
                }
            }
            Phase::Providers {
                auth_type,
                items,
                selected,
            } => {
                text.push_str(&crate::theme::foreground(
                    "accent",
                    &format!("\n── Login · {} ──\n", auth_type_label(*auth_type)),
                ));
                const VISIBLE: usize = 10;
                let start = selected
                    .saturating_sub(VISIBLE / 2)
                    .min(items.len().saturating_sub(VISIBLE));
                for (index, item) in items.iter().enumerate().skip(start).take(VISIBLE) {
                    let marker = if index == *selected { "›" } else { " " };
                    let line = format!("{marker} {} · {}", item.name, status_label(item));
                    let line = if index == *selected {
                        crate::theme::foreground("text", &line)
                    } else {
                        crate::theme::foreground("muted", &line)
                    };
                    text.push_str(&line);
                    text.push('\n');
                }
                if items.len() > VISIBLE {
                    text.push_str(&crate::theme::foreground(
                        "muted",
                        &format!("  ({}/{})", selected + 1, items.len()),
                    ));
                    text.push('\n');
                }
            }
            Phase::Running {
                prompt,
                notices,
                status,
            } => {
                text.push_str(&crate::theme::foreground(
                    "accent",
                    &format!(
                        "\n── Login · {} ──\n",
                        sanitize_single_line(&login.provider)
                    ),
                ));
                for notice in notices {
                    text.push_str(&crate::theme::foreground("muted", notice));
                    text.push('\n');
                }
                text.push_str(&crate::theme::foreground("muted", status));
                text.push('\n');
                if let Some(active) = prompt {
                    text.push_str(&crate::theme::foreground("text", active.prompt.message()));
                    text.push('\n');
                    match &active.prompt {
                        LoginPrompt::Select { options, .. } => {
                            for (index, option) in options.iter().enumerate() {
                                let marker = if index == active.selected { "›" } else { " " };
                                text.push_str(&crate::theme::foreground(
                                    if index == active.selected {
                                        "text"
                                    } else {
                                        "muted"
                                    },
                                    &format!("{marker} {}", option.label),
                                ));
                                text.push('\n');
                            }
                        }
                        _ => {
                            let value = active.value();
                            let shown = if active.is_secret() {
                                "•".repeat(value.chars().count())
                            } else {
                                sanitize_single_line(&value)
                            };
                            let placeholder = prompt_placeholder(&active.prompt);
                            if shown.is_empty()
                                && let Some(placeholder) = placeholder
                            {
                                text.push_str(&crate::theme::foreground(
                                    "muted",
                                    &format!("  {placeholder}"),
                                ));
                                text.push('\n');
                            }
                            text.push_str(&crate::theme::foreground(
                                "text",
                                &format!("  {shown}█"),
                            ));
                            text.push('\n');
                        }
                    }
                }
            }
        }
        Some(text)
    }

    fn login_ui(phase: Phase) -> LoginUi {
        LoginUi {
            phase,
            provider: "OpenAI".to_owned(),
            worker: None,
        }
    }

    fn login_app(phase: Phase) -> App {
        let mut app = App::new("OpenAI", None, "gpt", String::new(), None);
        app.login = Some(login_ui(phase));
        app
    }

    fn provider_item(
        name: &'static str,
        status: Option<vanora_core::LoginCredentialStatus>,
    ) -> LoginProviderInfo {
        LoginProviderInfo {
            id: name,
            name,
            auth_type: LoginAuthType::OAuth,
            status,
            subscription: true,
            login_label: None,
        }
    }

    fn secret_prompt() -> ActivePrompt {
        ActivePrompt {
            id: 1,
            prompt: LoginPrompt::Secret {
                message: "Enter OpenAI API key".to_owned(),
                placeholder: Some("sk-…".to_owned()),
            },
            chars: "sk-super-secret".chars().collect(),
            cursor: 15,
            selected: 0,
        }
    }

    fn panel_fixtures() -> Vec<(&'static str, App)> {
        let mut auth_type = App::new("OpenAI", None, "gpt", String::new(), None);
        open_test_auth_type_panel(&mut auth_type);

        let providers = login_app(Phase::Providers {
            auth_type: LoginAuthType::OAuth,
            items: vec![
                provider_item(
                    "anthropic",
                    Some(vanora_core::LoginCredentialStatus {
                        auth_type: LoginAuthType::OAuth,
                        source: "stored credential".to_owned(),
                    }),
                ),
                provider_item(
                    "openai",
                    Some(vanora_core::LoginCredentialStatus {
                        auth_type: LoginAuthType::ApiKey,
                        source: "OPENAI_API_KEY".to_owned(),
                    }),
                ),
                provider_item("radius", None),
            ],
            selected: 1,
        });

        let mut paged = login_app(Phase::Providers {
            auth_type: LoginAuthType::ApiKey,
            items: PROVIDER_NAMES
                .iter()
                .map(|name| provider_item(name, None))
                .collect(),
            selected: 11,
        });
        paged.login.as_mut().expect("login").provider = "GitHub Enterprise".to_owned();

        let select_option = |label: &str| vanora_core::LoginPromptOption {
            id: label.to_owned(),
            label: label.to_owned(),
            description: None,
        };
        let mut select = ActivePrompt::new(
            2,
            LoginPrompt::Select {
                message: "Choose an account".to_owned(),
                options: vec![select_option("personal"), select_option("work")],
            },
        );
        select.selected = 1;

        let text_prompt = ActivePrompt::new(
            3,
            LoginPrompt::text_with_placeholder("Workspace", "company.ghe.com"),
        );
        let mut filled_text = ActivePrompt::new(4, LoginPrompt::text("Workspace"));
        for ch in "company.ghe.com".chars() {
            filled_text.insert(ch);
        }

        vec![
            ("auth type list", auth_type),
            ("provider list", providers),
            ("provider list paging", paged),
            (
                "running select prompt",
                login_app(Phase::Running {
                    prompt: Some(select),
                    notices: vec!["Opening a browser tab…".to_owned()],
                    status: "Waiting for authorization".to_owned(),
                }),
            ),
            (
                "running secret prompt",
                login_app(Phase::Running {
                    prompt: Some(secret_prompt()),
                    notices: Vec::new(),
                    status: "Waiting for input…".to_owned(),
                }),
            ),
            (
                "running empty text prompt",
                login_app(Phase::Running {
                    prompt: Some(text_prompt),
                    notices: Vec::new(),
                    status: String::new(),
                }),
            ),
            (
                "running filled text prompt",
                login_app(Phase::Running {
                    prompt: Some(filled_text),
                    notices: Vec::new(),
                    status: "Checking the workspace".to_owned(),
                }),
            ),
            (
                "running without a prompt",
                login_app(Phase::Running {
                    prompt: None,
                    notices: Vec::new(),
                    status: "Waiting for authentication…".to_owned(),
                }),
            ),
            (
                "running with a finished notice",
                login_app(Phase::Running {
                    prompt: None,
                    notices: vec!["✓ Signed in to the account".to_owned()],
                    status: "Login finished".to_owned(),
                }),
            ),
            (
                "running with an error notice",
                login_app(Phase::Running {
                    prompt: None,
                    notices: vec![
                        "✓ Token received".to_owned(),
                        "✗ Could not store the credential".to_owned(),
                    ],
                    status: "Login failed".to_owned(),
                }),
            ),
        ]
    }

    #[test]
    fn login_panel_paints_the_same_cells_as_the_ansi_rows() {
        init_theme();
        let mut cases = 0;
        for (label, app) in panel_fixtures() {
            let legacy = legacy_render_panel(&app).expect("the fixture opens a login panel");
            let panel = render_panel(&app).expect("the fixture opens a login panel");
            for width in PANEL_WIDTHS {
                equivalence::assert_same_rows(
                    &format!("login {label} width {width}"),
                    &text::wrap_ansi(&text::to_ansi(&panel), width),
                    &wrap_text(&legacy, width),
                    width as u16,
                );
                cases += 1;
            }
        }
        assert_eq!(cases, 10 * PANEL_WIDTHS.len());
    }
}
