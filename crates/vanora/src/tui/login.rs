//! `/login` and `/logout` commands, provider/account pickers, masked API-key input, and the
//! background login worker that talks to `vanora_core`.

use std::{
    collections::BTreeSet,
    future::Future,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::client::{RemoteModel, RemoteServerClient};
use crate::protocol::provider_auth::ProviderAuthEvent;
use crate::runtime::{
    CancellationToken, LoginAuthType, LoginInteraction, LoginNotice, LoginOptions, LoginOutcome,
    LoginPrompt, LoginProviderInfo, ModelRecord, login_device_id, login_provider_models,
    login_provider_name, login_providers, match_login_provider, perform_login,
    remove_provider_credential,
};
use anyhow::{Result, bail};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    style::Modifier,
    text::{Line, Span},
};
use tokio::sync::mpsc;
use unicode_segmentation::UnicodeSegmentation;

use super::{
    App, PickerMouseHits, PickerMouseTarget, PromptAutocompleteItem, RemoteModelCatalog,
    ScopedModelOption, clear_submitted_command, input::LineEditor, input::autocomplete_fuzzy_score,
    keymap, normalize_bracketed_paste, prompt_model_autocomplete_item, remote_model_catalog,
    sanitize_single_line, sanitize_terminal_text, widgets::text,
};

const MAX_NOTICE_LINES: usize = 12;

/// The provider rows a single frame of the provider list shows.
const PROVIDER_VISIBLE: usize = 10;

/// The partner providers pi marks with `✦`, most preferred first.
const PREFERRED_PROVIDER_IDS: [&str; 2] = ["radius", "openrouter"];

/// Whether the provider list configures a login or removes a stored credential.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LoginMode {
    Login,
    Logout,
}

pub(crate) struct LoginUi {
    phase: Phase,
    provider: String,
    worker: Option<LoginWorker>,
    sign_in: Option<SignIn>,
    details_offset: usize,
}

struct SignIn {
    url: String,
    code: Option<String>,
    copied_notice: Option<String>,
}

/// Host credential operations and the model catalog shared by that host's tabs.
pub(crate) struct RemoteProviderAuth {
    client: RemoteServerClient,
    catalog: Arc<Mutex<Arc<RemoteModelCatalog>>>,
    applied_catalog: Arc<RemoteModelCatalog>,
}

impl RemoteProviderAuth {
    pub(crate) fn new(
        client: RemoteServerClient,
        catalog: Arc<Mutex<Arc<RemoteModelCatalog>>>,
        applied_catalog: Arc<RemoteModelCatalog>,
    ) -> Self {
        Self {
            client,
            catalog,
            applied_catalog,
        }
    }
}

#[derive(Clone, Copy)]
enum AuthOperation {
    Catalog,
    Login,
    Logout,
}

struct LoginWorker {
    operation: AuthOperation,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
    events: mpsc::UnboundedReceiver<LoginEvent>,
    inputs: mpsc::UnboundedSender<LoginInput>,
}

impl Drop for LoginWorker {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.task.abort();
    }
}

enum Phase {
    AuthType {
        options: Vec<AuthOption>,
        selected: usize,
        providers: Vec<LoginProviderInfo>,
    },
    Providers {
        mode: LoginMode,
        items: Vec<LoginProviderInfo>,
        selected: usize,
        query: LineEditor,
    },
    Running {
        prompt: Option<ActivePrompt>,
        notices: Vec<NoticeLine>,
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
    Catalog(CatalogAction, Result<Vec<LoginProviderInfo>>),
    LoggedOut(Result<bool>, Option<Vec<RemoteModel>>),
    RemoteLoggedIn(LoginOutcome, Result<Vec<RemoteModel>>),
}

/// One painted login notice row and the theme token it prints with.
struct NoticeLine {
    text: String,
    token: &'static str,
    url: Option<String>,
}

impl NoticeLine {
    fn new(token: &'static str, text: &str) -> Self {
        Self {
            text: sanitize_terminal_text(text),
            token,
            url: None,
        }
    }
}

struct LoginCompletion {
    outcome: Option<LoginOutcome>,
    models: Vec<ModelRecord>,
    error: Option<String>,
    refresh_error: Option<String>,
}

struct LoginInput {
    id: u64,
    value: String,
}

enum CatalogAction {
    Login(Option<String>),
    Logout,
}

/// Open the existing selectors against the credential store of the active Core.
pub(super) fn handle_login_command(app: &mut App, prompt: &str) -> bool {
    if prompt.trim() == "/logout" {
        return super::commands::handle_tui_logout_command(app, prompt);
    }
    let Some(parsed) = parse_login_command(prompt) else {
        return false;
    };
    if credential_command_ready(app, prompt) {
        match parsed {
            Ok(reference) => load_catalog(app, CatalogAction::Login(reference)),
            Err(message) => app.status = message,
        }
    }
    true
}

pub(super) fn credential_command_ready(app: &mut App, prompt: &str) -> bool {
    clear_submitted_command(app, prompt);
    if app.remote_access.is_some() && app.remote_provider_auth.is_none() {
        app.status = "Provider credentials require host access".to_owned();
        return false;
    }
    if app.login.is_some() {
        app.status = "Finish or cancel the current login first".to_owned();
        return false;
    }
    true
}

pub(super) fn open(app: &mut App) {
    load_catalog(app, CatalogAction::Login(None));
}

pub(super) fn open_logout(app: &mut App) {
    load_catalog(app, CatalogAction::Logout);
}

/// Terminal program status while `/login` or `/logout` waits on user input.
/// Never includes characters typed into a secret or code prompt.
pub(crate) fn blocked_status(app: &App) -> Option<crate::tui::ProgramStatus> {
    let ui = app.login.as_ref()?;
    match &ui.phase {
        Phase::AuthType { .. } => Some(crate::tui::ProgramStatus::blocked(
            crate::tui::BlockedKind::Login,
            Some("Sign in"),
        )),
        Phase::Providers {
            mode: LoginMode::Login,
            ..
        } => Some(crate::tui::ProgramStatus::blocked(
            crate::tui::BlockedKind::Login,
            Some("Select a provider to sign in"),
        )),
        Phase::Providers {
            mode: LoginMode::Logout,
            ..
        } => Some(crate::tui::ProgramStatus::blocked(
            crate::tui::BlockedKind::Login,
            Some("Select a provider to sign out"),
        )),
        Phase::Running {
            prompt: Some(active),
            ..
        } => {
            let message = match &active.prompt {
                LoginPrompt::Secret { message, .. }
                | LoginPrompt::Text { message, .. }
                | LoginPrompt::Select { message, .. }
                | LoginPrompt::ManualCode { message, .. } => message.as_str(),
            };
            Some(crate::tui::ProgramStatus::blocked(
                crate::tui::BlockedKind::Login,
                Some(message),
            ))
        }
        Phase::Running { prompt: None, .. } => None,
    }
}

fn load_catalog(app: &mut App, action: CatalogAction) {
    if let Some(client) = app
        .remote_provider_auth
        .as_ref()
        .map(|auth| auth.client.clone())
    {
        spawn_worker(
            app,
            "Core host",
            AuthOperation::Catalog,
            "Loading provider credentials…",
            move |events, _, _| async move {
                let result = client.provider_login_catalog().await;
                let _ = events.send(LoginEvent::Catalog(action, result));
            },
        );
    } else {
        show_catalog(app, action, login_providers(None));
    }
}

fn show_catalog(app: &mut App, action: CatalogAction, result: Result<Vec<LoginProviderInfo>>) {
    let providers = match result {
        Ok(providers) => providers,
        Err(error) => {
            show_login_error(
                app,
                format!("Could not read provider credentials: {error:#}"),
            );
            return;
        }
    };
    match action {
        CatalogAction::Logout => show_logout_picker(app, providers),
        CatalogAction::Login(None) => show_auth_type(app, providers, None),
        CatalogAction::Login(Some(reference)) => {
            let matches = match_login_provider(&reference);
            if matches.is_empty() {
                let available = providers
                    .iter()
                    .map(|provider| provider.id.as_str())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>()
                    .join(", ");
                app.status = format!(
                    "Unknown provider {:?}. Providers: {}",
                    sanitize_single_line(&reference),
                    sanitize_single_line(&available)
                );
            } else {
                show_auth_type(app, providers, Some(matches));
            }
        }
    }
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

fn show_auth_type(
    app: &mut App,
    providers: Vec<LoginProviderInfo>,
    filter: Option<Vec<&'static str>>,
) {
    let providers = providers
        .into_iter()
        .filter(|provider| {
            filter
                .as_ref()
                .is_none_or(|ids| ids.contains(&provider.id.as_str()))
        })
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
                .as_deref()
                .map(sanitize_single_line)
                .unwrap_or_else(|| "Sign in with an account".to_owned()),
            None => "Sign in with an account".to_owned(),
        };
        options.push(AuthOption {
            auth_type: LoginAuthType::OAuth,
            label,
            description: sanitize_single_line(
                provider
                    .login_label
                    .as_deref()
                    .unwrap_or("Use a provider subscription account"),
            ),
        });
    }
    if providers
        .iter()
        .any(|provider| provider.auth_type == LoginAuthType::ApiKey)
    {
        options.push(AuthOption {
            auth_type: LoginAuthType::ApiKey,
            label: "Sign in with an API key".to_owned(),
            description: "Store a provider API key on the Core host".to_owned(),
        });
    }
    if options.is_empty() {
        app.status = "No login methods available".to_owned();
        return;
    }
    if options.len() == 1 {
        let auth_type = options[0].auth_type;
        show_provider_picker(app, auth_type, providers);
        return;
    }
    app.login = Some(LoginUi {
        phase: Phase::AuthType {
            options,
            selected: 0,
            providers,
        },
        provider: String::new(),
        worker: None,
        sign_in: None,
        details_offset: 0,
    });
    app.scroll_from_bottom = 0;
    app.status =
        "Select authentication method · ↑/↓ select · Enter confirm · Esc cancel".to_owned();
}

fn show_provider_picker(
    app: &mut App,
    auth_type: LoginAuthType,
    providers: Vec<LoginProviderInfo>,
) {
    let items = providers
        .into_iter()
        .filter(|provider| provider.auth_type == auth_type)
        .collect::<Vec<_>>();
    if items.is_empty() {
        app.status = "No login providers available".to_owned();
        return;
    }
    if items.len() == 1 {
        let provider = &items[0];
        start_login(app, provider.id.clone(), provider.auth_type);
        return;
    }
    app.login = Some(LoginUi {
        phase: Phase::Providers {
            mode: LoginMode::Login,
            items,
            selected: 0,
            query: LineEditor::default(),
        },
        provider: String::new(),
        worker: None,
        sign_in: None,
        details_offset: 0,
    });
    app.scroll_from_bottom = 0;
    app.status = format!(
        "Select {} provider · type to search · ↑/↓ select · Enter confirm · Esc cancel",
        auth_type_label(auth_type)
    );
}

/// Open the provider list in logout mode: only providers with a stored credential, no
/// configured/not-configured suffix, and Enter removes the selected credential.
fn show_logout_picker(app: &mut App, providers: Vec<LoginProviderInfo>) {
    let items = providers
        .into_iter()
        .filter(|provider| {
            provider.status.as_ref().is_some_and(|status| {
                status.source == "stored credential" && status.auth_type == provider.auth_type
            })
        })
        .collect();
    app.login = Some(LoginUi {
        phase: Phase::Providers {
            mode: LoginMode::Logout,
            items,
            selected: 0,
            query: LineEditor::default(),
        },
        provider: String::new(),
        worker: None,
        sign_in: None,
        details_offset: 0,
    });
    app.scroll_from_bottom = 0;
    app.status =
        "Select provider to logout · type to search · ↑/↓ select · Enter confirm · Esc cancel"
            .to_owned();
}

fn start_login(app: &mut App, provider_id: String, auth_type: LoginAuthType) {
    let name = sanitize_single_line(login_provider_name(&provider_id).unwrap_or(&provider_id));
    if let Some(client) = app
        .remote_provider_auth
        .as_ref()
        .map(|auth| auth.client.clone())
    {
        spawn_worker(
            app,
            &name,
            AuthOperation::Login,
            "Starting login on the Core host…",
            move |events, inputs, _| async move {
                if let Err(error) =
                    run_remote_login(client, &provider_id, auth_type, &events, inputs).await
                {
                    let _ = events.send(LoginEvent::Finished(Box::new(LoginCompletion {
                        outcome: None,
                        models: Vec::new(),
                        error: Some(format!("{error:#}")),
                        refresh_error: None,
                    })));
                }
            },
        );
        return;
    }

    let device_id = if provider_id == "openai" && auth_type == LoginAuthType::OAuth {
        match login_device_id() {
            Ok(device_id) => Some(device_id),
            Err(error) => {
                show_login_error(
                    app,
                    format!("Could not prepare the OpenAI device ID: {error:#}"),
                );
                return;
            }
        }
    } else {
        None
    };
    spawn_worker(
        app,
        &name,
        AuthOperation::Login,
        "Starting login…",
        move |events, inputs, cancel| {
            run_login_worker(
                provider_id,
                auth_type,
                device_id,
                events,
                Arc::new(tokio::sync::Mutex::new(inputs)),
                cancel,
            )
        },
    );
}

pub(super) fn start_logout(app: &mut App, provider_id: String) {
    let name = sanitize_single_line(login_provider_name(&provider_id).unwrap_or(&provider_id));
    let client = app
        .remote_provider_auth
        .as_ref()
        .map(|auth| auth.client.clone());
    spawn_worker(
        app,
        &name,
        AuthOperation::Logout,
        "Removing stored credentials…",
        move |events, _, _| async move {
            let (result, models) = if let Some(client) = client {
                let result = client.logout_provider(&provider_id).await;
                let models = if matches!(result, Ok(true)) {
                    client.list_models().await.ok()
                } else {
                    None
                };
                (result, models)
            } else {
                (remove_provider_credential(&provider_id).await, None)
            };
            let _ = events.send(LoginEvent::LoggedOut(result, models));
        },
    );
}

fn spawn_worker<F, Fut>(
    app: &mut App,
    provider: &str,
    operation: AuthOperation,
    status: &str,
    start: F,
) where
    F: FnOnce(
        mpsc::UnboundedSender<LoginEvent>,
        mpsc::UnboundedReceiver<LoginInput>,
        CancellationToken,
    ) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (events_tx, events) = mpsc::unbounded_channel();
    let (inputs, inputs_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let task = tokio::spawn(start(events_tx, inputs_rx, cancel.clone()));
    app.login = Some(LoginUi {
        phase: Phase::Running {
            prompt: None,
            notices: Vec::new(),
            status: status.to_owned(),
        },
        provider: provider.to_owned(),
        worker: Some(LoginWorker {
            operation,
            cancel,
            task,
            events,
            inputs,
        }),
        sign_in: None,
        details_offset: 0,
    });
    app.cancel_prompt_autocomplete();
    app.scroll_from_bottom = 0;
    app.status = format!("{status} · Esc cancels");
}

async fn run_remote_login(
    client: RemoteServerClient,
    provider: &str,
    auth_type: LoginAuthType,
    events: &mpsc::UnboundedSender<LoginEvent>,
    mut inputs: mpsc::UnboundedReceiver<LoginInput>,
) -> Result<()> {
    let mut connection = client.login_provider(provider, auth_type).await?;
    loop {
        tokio::select! {
            biased;
            input = inputs.recv() => match input {
                Some(LoginInput { id, value }) => connection.answer(id, value).await?,
                None => return Ok(()),
            },
            event = connection.receive_event() => match event? {
                ProviderAuthEvent::Prompt { id, prompt } => events.send(LoginEvent::Prompt { id, prompt })?,
                ProviderAuthEvent::Notice { notice } => events.send(LoginEvent::Notice(notice))?,
                ProviderAuthEvent::Failed { error } => bail!("{error}"),
                ProviderAuthEvent::LoggedIn { outcome } => {
                    let _ = events.send(LoginEvent::Notice(LoginNotice::progress("Refreshing the authenticated model catalog…")));
                    let models = client.list_models().await;
                    let _ = events.send(LoginEvent::RemoteLoggedIn(outcome, models));
                    return Ok(());
                }
                _ => bail!("The Core returned an unexpected provider authentication event."),
            }
        }
    }
}

async fn run_login_worker(
    provider_id: String,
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
                        Some(LoginInput {
                            id: answer_id,
                            value,
                        }) if answer_id == id => return Ok(value),
                        Some(LoginInput { .. }) => continue,
                        None => bail!("Login cancelled"),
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
        open_browser: crate::tui::hyperlinks::can_open_browser_locally(),
        ..LoginOptions::default()
    };
    let result = perform_login(&provider_id, auth_type, &interaction, &options).await;
    let completion = match result {
        Ok(outcome) => {
            let _ = events.send(LoginEvent::Notice(LoginNotice::progress(
                "Refreshing the authenticated model catalog...",
            )));
            // The Vanora provider remembers its catalog during sign-in; refreshing it here would
            // re-enter the catalog refresh path that calls login_provider_models.
            if provider_id != "vanora" {
                let _ = crate::runtime::refresh_provider_model_catalog_with_diagnostics(
                    &provider_id,
                    None,
                    None,
                    std::time::Duration::from_millis(
                        crate::runtime::MODEL_CATALOG_REFRESH_TIMEOUT_MS,
                    ),
                    |warning| log::warn!("vanora: {warning}"),
                )
                .await;
            }
            let (models, refresh_error) = match login_provider_models(&provider_id).await {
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
    apply_remote_model_catalog(app);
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
                    if let Phase::Running {
                        prompt,
                        notices,
                        status,
                    } = &mut login.phase
                    {
                        if matches!(
                            notice,
                            LoginNotice::AuthUrl { .. }
                                | LoginNotice::DeviceCode { .. }
                                | LoginNotice::Info { .. }
                        ) {
                            login.details_offset = 0;
                        }
                        if matches!(notice, LoginNotice::DeviceCode { .. }) && prompt.is_none() {
                            // The device notice now owns the progress message in the panel.
                            if app.status.strip_suffix(" · Esc cancels") == Some(status.as_str()) {
                                app.status = "Esc cancels".to_owned();
                            }
                            status.clear();
                        }
                        push_notice(notices, &mut login.sign_in, notice);
                    }
                }
                Ok(LoginEvent::Catalog(action, catalog)) => {
                    keep = false;
                    show_catalog(app, action, catalog);
                    break;
                }
                Ok(LoginEvent::LoggedOut(result, models)) => {
                    keep = false;
                    if let Some(models) = models {
                        set_remote_model_catalog(app, models);
                    }
                    app.status = logout_status(&login.provider, result);
                    break;
                }
                Ok(LoginEvent::RemoteLoggedIn(outcome, models)) => {
                    keep = false;
                    finish_remote_login(app, outcome, models);
                    break;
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

fn set_remote_model_catalog(app: &mut App, models: Vec<RemoteModel>) {
    if let Some(auth) = &app.remote_provider_auth {
        *auth.catalog.lock().unwrap_or_else(PoisonError::into_inner) =
            Arc::new(remote_model_catalog(models));
    }
    apply_remote_model_catalog(app);
}

fn apply_remote_model_catalog(app: &mut App) {
    let Some(auth) = &mut app.remote_provider_auth else {
        return;
    };
    let catalog = auth.catalog.lock().unwrap_or_else(PoisonError::into_inner);
    if !Arc::ptr_eq(&auth.applied_catalog, &catalog) {
        app.model_autocomplete_items = catalog.items.clone();
        app.remote_fast_models = catalog.fast_models.clone();
        app.scoped_model_options = catalog.scoped_options.clone();
        auth.applied_catalog = Arc::clone(&catalog);
    }
}

fn finish_remote_login(app: &mut App, outcome: LoginOutcome, models: Result<Vec<RemoteModel>>) {
    let name = sanitize_single_line(&outcome.provider_name);
    let auth = match outcome.auth_type {
        LoginAuthType::OAuth => "an account",
        LoginAuthType::ApiKey => "an API key",
    };
    app.status = match models {
        Ok(models) => {
            let selected = login_model_after_auth(
                app.current_model_value.as_deref(),
                &outcome.provider_id,
                models
                    .iter()
                    .map(|model| (model.provider.as_str(), model.id.as_str())),
            );
            if let Some(model) = selected {
                app.pending_login_model = Some(model);
            }
            let count = models
                .iter()
                .filter(|model| model.provider == outcome.provider_id)
                .count();
            set_remote_model_catalog(app, models);
            format!("Logged in to {name} with {auth} on the Core host · {count} model(s) available")
        }
        Err(error) => {
            // The catalog listing failed, but a current model from the
            // authenticated provider still has to adopt the new credential.
            if let Some(model) = login_model_after_auth(
                app.current_model_value.as_deref(),
                &outcome.provider_id,
                std::iter::empty(),
            ) {
                app.pending_login_model = Some(model);
            }
            app.append_transcript_notice(
                "warning",
                format!("Model catalog refresh after login failed: {error:#}"),
            );
            format!("Logged in to {name} with {auth} on the Core host")
        }
    };
}

/// The model an attached session should switch to after authenticating
/// `provider_id`.
///
/// Keep the model the session already uses when it belongs to that provider so
/// a re-login refreshes its credential without changing the user's selection.
/// Otherwise take the first model the refreshed catalog lists for the provider.
fn login_model_after_auth<'a>(
    current: Option<&str>,
    provider_id: &str,
    models: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Option<String> {
    if let Some(current) = current
        && current
            .split_once('/')
            .is_some_and(|(provider, _)| provider == provider_id)
    {
        return Some(current.to_owned());
    }
    models
        .into_iter()
        .find(|(provider, model)| *provider == provider_id && !model.is_empty())
        .map(|(provider, model)| format!("{provider}/{model}"))
}

/// Add the just-refreshed provider models to the pickers that list them.
fn merge_login_models(app: &mut App, provider_id: &str, models: &[ModelRecord]) {
    for model in models.iter().filter(|model| model.provider == provider_id) {
        let item = prompt_model_autocomplete_item(&model.provider, &model.id, Some(&model.name));
        if !app
            .model_autocomplete_items
            .iter()
            .any(|candidate| candidate.value == item.value)
        {
            app.model_autocomplete_items.push(item);
        }
        if !app
            .scoped_model_options
            .iter()
            .any(|option| option.provider == model.provider && option.model_id == model.id)
        {
            app.scoped_model_options.push(ScopedModelOption {
                provider: model.provider.clone(),
                model_id: model.id.clone(),
                name: model.name.clone(),
            });
        }
    }
}

fn show_login_error(app: &mut App, message: String) {
    app.status.clear();
    app.append_transcript_notice("error", message);
}

fn finish(app: &mut App, provider: &str, completion: LoginCompletion) {
    if let Some(error) = completion.error {
        show_login_error(app, format!("Login to {provider} failed: {error}"));
        return;
    }
    let Some(outcome) = completion.outcome else {
        show_login_error(app, "Login finished without a credential".to_owned());
        return;
    };
    let selected = login_model_after_auth(
        app.current_model_value.as_deref(),
        &outcome.provider_id,
        completion
            .models
            .iter()
            .map(|model| (model.provider.as_str(), model.id.as_str())),
    );
    if let Some(model) = selected {
        app.pending_login_model = Some(model);
    }
    merge_login_models(app, &outcome.provider_id, &completion.models);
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
        app.append_transcript_notice(
            "warning",
            format!("Model catalog refresh after login failed: {error}"),
        );
    }
    app.status = status;
}

fn push_notice(notices: &mut Vec<NoticeLine>, sign_in: &mut Option<SignIn>, notice: LoginNotice) {
    match notice {
        LoginNotice::Info { message, links } => {
            notices.extend(message.lines().map(|line| NoticeLine::new("muted", line)));
            for link in links {
                if let Some(label) = link.label {
                    let label = sanitize_single_line(&label);
                    notices.push(NoticeLine::new("muted", &label));
                }
                notices.push(NoticeLine {
                    text: sanitize_single_line(&link.url),
                    token: "accent",
                    url: Some(link.url),
                });
            }
        }
        LoginNotice::AuthUrl { url, instructions } => {
            *sign_in = Some(SignIn {
                url,
                code: None,
                copied_notice: None,
            });
            if let Some(instructions) = instructions {
                notices.extend(
                    instructions
                        .lines()
                        .map(|line| NoticeLine::new("warning", line)),
                );
            }
        }
        LoginNotice::DeviceCode {
            user_code,
            verification_uri,
            expires_in_seconds,
        } => {
            *sign_in = Some(SignIn {
                url: verification_uri,
                code: Some(sanitize_single_line(&user_code)),
                copied_notice: None,
            });
            let mut text = "Waiting for authentication…".to_owned();
            if let Some(seconds) = expires_in_seconds {
                text.push_str(&format!(" (expires in {})", format_duration(seconds)));
            }
            notices.push(NoticeLine::new("muted", &text));
        }
        LoginNotice::Progress(message) => {
            notices.extend(message.lines().map(|line| NoticeLine::new("muted", line)));
        }
        LoginNotice::ClearPrompt => return,
    }
    if notices.len() > MAX_NOTICE_LINES {
        let excess = notices.len() - MAX_NOTICE_LINES;
        notices.drain(..excess);
    }
}

fn click_gesture() -> &'static str {
    match (
        cfg!(target_os = "macos"),
        crate::tui::hyperlinks::uses_shift_click_to_open(),
    ) {
        (true, true) => "Shift+Cmd+click",
        (true, false) => "Cmd+click",
        (false, true) => "Shift+Ctrl+click",
        (false, false) => "Ctrl+click",
    }
}

/// The sign-in URL hint follows the current keymap and terminal environment.
fn url_hint(copy_keys: &str) -> String {
    format!("{} to open · {copy_keys} to copy", click_gesture())
}

fn device_url_hint(copy_keys: &str) -> String {
    format!(
        "Enter to copy code · {} to open · {copy_keys} to copy URL",
        click_gesture()
    )
}

/// Records inline confirmation inside the open `/login` card when clicking a
/// link in a remote SSH session copies it instead of spawning a dead remote
/// browser.
pub(crate) fn record_copied_url_from_click(app: &mut App) {
    if let Some(sign_in) = app.login.as_mut().and_then(|login| login.sign_in.as_mut()) {
        sign_in.copied_notice =
            Some("Copied URL to clipboard · Hold Shift+click to open".to_owned());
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
        matches!(
            &self.prompt,
            LoginPrompt::Secret { .. } | LoginPrompt::ManualCode { .. }
        )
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

/// Whether the open `/login` panel currently focuses a text field that accepts pasted text.
pub(super) fn accepts_paste(app: &App) -> bool {
    paste_focus(app).is_some()
}

pub(super) fn paste_focus(app: &App) -> Option<u64> {
    let login = app.login.as_ref()?;
    match &login.phase {
        Phase::Providers { .. } => Some(0),
        Phase::Running {
            prompt: Some(active),
            ..
        } if !matches!(active.prompt, LoginPrompt::Select { .. }) => Some(active.id),
        _ => None,
    }
}

#[cfg(test)]
pub(super) fn clipboard_query(app: &App) -> Option<&str> {
    match &app.login.as_ref()?.phase {
        Phase::Providers { query, .. } => Some(query),
        _ => None,
    }
}

pub(super) fn diagnostics(app: &App) -> impl Iterator<Item = &str> {
    app.login
        .as_ref()
        .and_then(|login| match &login.phase {
            Phase::Running { notices, .. } => Some(notices.as_slice()),
            _ => None,
        })
        .into_iter()
        .flatten()
        .filter(|notice| matches!(notice.token, "warning" | "error"))
        .map(|notice| notice.text.as_str())
}

/// Cancel and close `/login` cleanly without clearing the background prompt draft.
pub(super) fn cancel(app: &mut App) -> bool {
    let Some(login) = app.login.take() else {
        return false;
    };
    app.status = match &login.phase {
        Phase::AuthType { .. } => "Login cancelled",
        Phase::Providers {
            mode: LoginMode::Login,
            ..
        } => "Login cancelled",
        Phase::Providers {
            mode: LoginMode::Logout,
            ..
        } => "Logout cancelled",
        Phase::Running { .. } => match login.worker.as_ref().map(|worker| worker.operation) {
            Some(AuthOperation::Logout) => "Closed the credential removal panel",
            Some(AuthOperation::Catalog) => "Closed the provider credential list",
            _ => "Login cancelled",
        },
    }
    .to_owned();
    true
}

/// Route a bracketed paste into the active login text prompt or the provider picker's query.
/// Select prompts and the auth-type picker have no text field, so the paste is ignored there.
pub(super) fn handle_paste(app: &mut App, text: &str) -> bool {
    let Some(login) = app.login.as_mut() else {
        return false;
    };
    match &mut login.phase {
        Phase::Providers {
            items,
            selected,
            query,
            ..
        } => {
            let text = normalize_bracketed_paste(text)
                .chars()
                .filter(|ch| *ch != '\n')
                .filter(|ch| accepts_text(*ch, KeyModifiers::NONE))
                .collect::<String>();
            query.insert(&text);
            *selected = (*selected).min(
                filtered_provider_indices(items, &query.query)
                    .len()
                    .saturating_sub(1),
            );
            true
        }
        Phase::Running {
            prompt: Some(active),
            ..
        } => {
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
        _ => false,
    }
}

pub(super) fn handle_key(app: &mut App, key: KeyEvent, hits: &PickerMouseHits) -> bool {
    handle_key_with_actions(
        app,
        key,
        hits,
        |app, subject, value| {
            let (status, delivery) =
                crate::tui::commands::copy_text_to_clipboard_with_delivery(subject, value);
            let copied = delivery != crate::tui::commands::ClipboardCopyDelivery::Failed;
            app.report_clipboard_copy(status, delivery);
            copied
        },
        |url| {
            if crate::tui::hyperlinks::can_open_browser_locally() {
                let _ = crate::tui::hyperlinks::open_url(url);
            }
        },
    )
}

#[cfg(test)]
fn handle_key_with_copier(
    app: &mut App,
    key: KeyEvent,
    hits: &PickerMouseHits,
    copy_url: impl FnOnce(&str) -> String,
) -> bool {
    handle_key_with_actions(
        app,
        key,
        hits,
        |app, _subject, value| {
            let status = copy_url(value);
            let copied = !status.starts_with("Could not copy");
            app.status = status;
            copied
        },
        |_| {},
    )
}

fn handle_key_with_actions(
    app: &mut App,
    key: KeyEvent,
    hits: &PickerMouseHits,
    copy_text: impl FnOnce(&mut App, &str, &str) -> bool,
    open_url: impl FnOnce(&str),
) -> bool {
    // Ctrl+C belongs to the app: the login panel must not make the exit gesture unreachable.
    if key.code == KeyCode::Char('c')
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::SHIFT)
    {
        return false;
    }
    if app.login.is_some()
        && app
            .keymap
            .current()
            .matches(&key, keymap::CLIPBOARD_PASTE_IMAGE)
    {
        return false;
    }
    let Some(mut login) = app.login.take() else {
        return false;
    };
    let worker_inputs = login.worker.as_ref().map(|worker| worker.inputs.clone());
    let current_keymap = app.keymap.current();
    let matches_copy_key = current_keymap.matches(&key, keymap::MESSAGE_COPY);
    let mut keep = true;
    match &mut login.phase {
        Phase::AuthType {
            options,
            selected,
            providers,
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
                    show_provider_picker(app, auth_type, std::mem::take(providers));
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
            mode,
            items,
            selected,
            query,
        } => {
            let visible = filtered_provider_indices(items, &query.query);
            let last = visible.len().saturating_sub(1);
            let page_size = || {
                hits.items
                    .iter()
                    .filter(|(_, row)| row.target == PickerMouseTarget::Login)
                    .count()
                    .max(1)
            };
            match key.code {
                KeyCode::Up => *selected = selected.saturating_sub(1),
                KeyCode::Down => *selected = (*selected + 1).min(last),
                KeyCode::PageUp => *selected = selected.saturating_sub(page_size()),
                KeyCode::PageDown => *selected = (*selected + page_size()).min(last),
                KeyCode::Enter => {
                    if let Some(item) = visible.get(*selected).and_then(|index| items.get(*index)) {
                        let provider_id = item.id.clone();
                        match mode {
                            LoginMode::Login => {
                                let auth_type = item.auth_type;
                                start_login(app, provider_id, auth_type);
                                return true;
                            }
                            LoginMode::Logout => {
                                start_logout(app, provider_id);
                                return true;
                            }
                        }
                    }
                }
                KeyCode::Esc => {
                    keep = false;
                    app.status = match mode {
                        LoginMode::Login => "Login cancelled",
                        LoginMode::Logout => "Logout cancelled",
                    }
                    .to_owned();
                }
                KeyCode::Home => query.set_cursor(0),
                KeyCode::End => query.set_cursor(usize::MAX),
                KeyCode::Left => query.move_left(),
                KeyCode::Right => query.move_right(),
                KeyCode::Backspace => {
                    query.delete_backward();
                    *selected = (*selected).min(
                        filtered_provider_indices(items, &query.query)
                            .len()
                            .saturating_sub(1),
                    );
                }
                KeyCode::Delete => {
                    query.delete_forward();
                    *selected = (*selected).min(
                        filtered_provider_indices(items, &query.query)
                            .len()
                            .saturating_sub(1),
                    );
                }
                KeyCode::Char(ch) if accepts_text(ch, key.modifiers) => {
                    query.insert(&ch.to_string());
                    *selected = (*selected).min(
                        filtered_provider_indices(items, &query.query)
                            .len()
                            .saturating_sub(1),
                    );
                }
                _ => {}
            }
        }
        Phase::Running { prompt, .. } => {
            if key.code == KeyCode::Esc {
                app.status = match login.worker.as_ref().map(|worker| worker.operation) {
                    Some(AuthOperation::Logout) => "Closed the credential removal panel",
                    Some(AuthOperation::Catalog) => "Closed the provider credential list",
                    _ => "Login cancelled",
                }
                .to_owned();
                return true;
            }
            if matches_copy_key
                && let Some(sign_in) = login.sign_in.as_mut()
                && (prompt.is_none()
                    || key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT))
            {
                if copy_text(app, "sign-in URL", &sign_in.url) {
                    sign_in.copied_notice = Some("Copied URL to clipboard".to_owned());
                }
                app.login = Some(login);
                return true;
            }
            if prompt.is_none()
                && key.code == KeyCode::Enter
                && key.modifiers.is_empty()
                && let Some(sign_in) = login.sign_in.as_mut()
                && let Some(code) = sign_in.code.clone()
            {
                if copy_text(app, "device code", &code) {
                    sign_in.copied_notice = Some("Copied device code to clipboard".to_owned());
                }
                open_url(&sign_in.url);
                app.login = Some(login);
                return true;
            }
            if let Some(scroll) = hits.login_scroll
                && let Some(offset) = scroll.offset_for(login.details_offset, key.code)
            {
                login.details_offset = offset;
                app.login = Some(login);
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
                                app.status = "Login cancelled".to_owned();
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
    if inputs.send(LoginInput { id, value: answer }).is_err() {
        app.status = "Login worker is unavailable".to_owned();
        return false;
    }
    true
}

impl LoginUi {
    pub(crate) fn picker_len(&self) -> Option<usize> {
        match &self.phase {
            Phase::AuthType { options, .. } => Some(options.len()),
            Phase::Providers { items, query, .. } => {
                Some(filtered_provider_indices(items, &query.query).len())
            }
            Phase::Running {
                prompt:
                    Some(ActivePrompt {
                        prompt: LoginPrompt::Select { options, .. },
                        ..
                    }),
                ..
            } => Some(options.len()),
            Phase::Running { .. } => None,
        }
    }

    pub(crate) fn picker_selection(&mut self) -> Option<&mut usize> {
        match &mut self.phase {
            Phase::AuthType { selected, .. } | Phase::Providers { selected, .. } => Some(selected),
            Phase::Running {
                prompt:
                    Some(ActivePrompt {
                        prompt: LoginPrompt::Select { .. },
                        selected,
                        ..
                    }),
                ..
            } => Some(selected),
            Phase::Running { .. } => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct LoginScroll {
    visible_rows: usize,
    max_offset: usize,
}

impl LoginScroll {
    fn offset_for(self, offset: usize, key: KeyCode) -> Option<usize> {
        let offset = offset.min(self.max_offset);
        let offset = match key {
            KeyCode::Up => offset.saturating_sub(1),
            KeyCode::Down => offset.saturating_add(1),
            KeyCode::PageUp => offset.saturating_sub(self.visible_rows),
            KeyCode::PageDown => offset.saturating_add(self.visible_rows),
            _ => return None,
        };
        Some(offset.min(self.max_offset))
    }
}

pub(super) struct LoginPanel {
    pub(crate) lines: Vec<Line<'static>>,
    pub(crate) items: Vec<(usize, usize)>,
    pub(crate) selected_row: Option<usize>,
    pub(crate) framed: bool,
    pub(crate) scroll: Option<LoginScroll>,
}

/// The login panel rows: every phase opens on the blank row its leading newline painted, and the
/// trailing newline of its last row leaves one empty row at the end.
pub(super) fn render_panel(app: &App, width: usize, max_rows: usize) -> Option<LoginPanel> {
    let login = app.login.as_ref()?;
    // The dock adds two borders and one separator around a framed panel.
    let framed_rows = max_rows.saturating_sub(3);
    let mut lines = vec![text::line(Vec::new())];
    let mut item_rows = Vec::new();
    let mut selected_row = None;
    let mut framed = true;
    let mut scroll = None;
    match &login.phase {
        Phase::AuthType {
            options, selected, ..
        } => {
            lines.push(accent_bold_row("Login"));
            let show_descriptions = framed_rows.saturating_sub(1) >= options.len() * 2;
            for (index, option) in options.iter().enumerate() {
                let marker = if index == *selected { "›" } else { " " };
                let row = format!("{marker} {}", option.label);
                item_rows.push((lines.len(), index));
                lines.push(if index == *selected {
                    selected_row = Some(lines.len());
                    text_row(row)
                } else {
                    muted_row(row)
                });
                if show_descriptions {
                    item_rows.push((lines.len(), index));
                    lines.push(muted_row(format!("    {}", option.description)));
                }
            }
        }
        Phase::Providers {
            mode,
            items,
            selected,
            query,
        } => {
            lines.push(accent_bold_row(provider_picker_title(*mode)));
            lines.push(text::line(Vec::new()));
            lines.push(query_row(query));
            lines.push(text::line(Vec::new()));
            let visible = filtered_provider_indices(items, &query.query);
            if visible.is_empty() {
                lines.push(muted_row(format!(
                    "  {}",
                    empty_provider_message(*mode, items, &query.query)
                )));
            } else {
                let start = selected
                    .saturating_sub(PROVIDER_VISIBLE / 2)
                    .min(visible.len().saturating_sub(PROVIDER_VISIBLE));
                for (position, index) in visible
                    .iter()
                    .enumerate()
                    .skip(start)
                    .take(PROVIDER_VISIBLE)
                {
                    if position == *selected {
                        selected_row = Some(lines.len());
                    }
                    item_rows.push((lines.len(), position));
                    lines.push(provider_row(&items[*index], *mode, position == *selected));
                }
                if start > 0 || visible.len() > PROVIDER_VISIBLE {
                    lines.push(muted_row(format!(
                        "  ({}/{})",
                        selected.saturating_add(1).min(visible.len()),
                        visible.len()
                    )));
                }
            }
        }
        Phase::Running {
            prompt,
            notices,
            status,
        } => {
            let provider = sanitize_single_line(&login.provider);
            let title = match login.worker.as_ref().map(|worker| worker.operation) {
                Some(AuthOperation::Logout) => format!("Logout from {provider}"),
                Some(AuthOperation::Catalog) => "Provider credentials".to_owned(),
                _ => format!("Login to {provider}"),
            };
            lines.push(accent_bold_row(title));
            let notices_start = lines.len();
            let sign_in_rows = login.sign_in.as_ref().map(|sign_in| {
                let copy_keys = app.keymap.current().display_keys(keymap::MESSAGE_COPY);
                let bounds = append_sign_in_rows(&mut lines, sign_in, width, &copy_keys);
                (bounds, copy_keys)
            });
            for notice in notices {
                let label = notice
                    .url
                    .as_deref()
                    .and_then(|url| crate::tui::hyperlinks::osc8_label(url, &notice.text));
                let row = styled_row(notice.token, label.as_deref().unwrap_or(&notice.text));
                lines.extend(text::wrap_lines(&[row], width));
            }
            if !status.is_empty() || login.sign_in.is_none() {
                lines.extend(text::wrap_lines(&[muted_row(status.as_str())], width));
            }
            if let Some(active) = prompt {
                let message = text_row(sanitize_single_line(active.prompt.message()));
                lines.extend(text::wrap_lines(&[message], width));
                match &active.prompt {
                    LoginPrompt::Select { options, .. } => {
                        for (index, option) in options.iter().enumerate() {
                            let marker = if index == active.selected { "›" } else { " " };
                            let row = format!("{marker} {}", sanitize_single_line(&option.label));
                            lines.push(if index == active.selected {
                                text_row(row)
                            } else {
                                muted_row(row)
                            });
                        }
                    }
                    _ => {
                        if active.chars.is_empty()
                            && let Some(placeholder) = prompt_placeholder(&active.prompt)
                        {
                            let placeholder =
                                muted_row(format!("  e.g., {}", sanitize_single_line(placeholder)));
                            lines.extend(text::wrap_lines(&[placeholder], width));
                        }
                        lines.push(prompt_row(active, width));
                    }
                }
            }
            if let Some(ActivePrompt {
                prompt: LoginPrompt::Select { options, .. },
                selected,
                ..
            }) = prompt
            {
                let start = lines.len() - options.len();
                item_rows.extend((0..options.len()).map(|index| (start + index, index)));
                selected_row = (*selected < options.len()).then(|| start + *selected);
            } else if lines.len() - 1 > framed_rows {
                let ((details_start, code_rows), copy_keys) = sign_in_rows
                    .map_or(((notices_start, 0..0), None), |(bounds, keys)| {
                        (bounds, Some(keys))
                    });
                let input = prompt.as_ref().and_then(|active| {
                    let row = lines.pop()?;
                    if matches!(active.prompt, LoginPrompt::ManualCode { .. }) && width >= 12 {
                        Some(prompt_row_with_prefix(active, width, "Paste> "))
                    } else {
                        Some(row)
                    }
                });
                let fixed_rows = code_rows.len() + usize::from(input.is_some());
                // Drop the frame before sacrificing rows for the device code or the editor.
                framed = framed_rows >= fixed_rows + 2;
                let room = if framed { framed_rows } else { max_rows };
                let input = input.filter(|_| room > 0);
                // Keep one row of scrollable details when there is room alongside the controls.
                let reserved = usize::from(input.is_some()) + usize::from(room > 1);
                let mut fixed = Vec::new();
                if code_rows.len() <= room.saturating_sub(reserved) {
                    fixed.extend(lines.drain(code_rows));
                }
                fixed.extend(input);
                let details = lines.split_off(details_start);
                lines.truncate(1);
                let (window, hit) = login_details_window(
                    details,
                    fixed,
                    room,
                    login.details_offset,
                    width,
                    copy_keys.as_deref(),
                );
                lines.extend(window);
                scroll = hit;
            }
        }
    }
    lines.push(text::line(Vec::new()));
    Some(LoginPanel {
        lines,
        items: item_rows,
        selected_row,
        framed,
        scroll,
    })
}

fn append_sign_in_rows(
    lines: &mut Vec<Line<'static>>,
    sign_in: &SignIn,
    width: usize,
    copy_keys: &str,
) -> (usize, std::ops::Range<usize>) {
    let heading = muted_row("Open this URL to sign in:");
    lines.extend(text::wrap_lines(&[heading], width));
    let url_start = lines.len();
    let label = sanitize_single_line(&sign_in.url);
    let indent = crate::tui::display_width(&label).saturating_add(2) <= width;
    let link = crate::tui::hyperlinks::osc8_label(&sign_in.url, &label).unwrap_or(label);
    let mut row = styled_row("accent", link);
    // The wrapper recognizes an OSC 8 link only when it occupies its own span.
    if indent {
        row.spans.insert(0, text::plain("  "));
    }
    lines.extend(text::wrap_lines(&[row], width));
    let code_start = lines.len();
    if let Some(code) = &sign_in.code {
        let label = format!("Code: {code}");
        let row = text_row(if crate::tui::display_width(&label) <= width {
            label
        } else {
            code.clone()
        });
        lines.extend(text::wrap_lines(&[row], width));
    }
    let code_rows = code_start..lines.len();
    let hint = if sign_in.code.is_some() {
        device_url_hint(copy_keys)
    } else {
        url_hint(copy_keys)
    };
    lines.extend(text::wrap_lines(&[styled_row("dim", hint)], width));
    if let Some(copied) = &sign_in.copied_notice {
        lines.extend(text::wrap_lines(
            &[styled_row("success", copied.as_str())],
            width,
        ));
    }
    (url_start, code_rows)
}

/// Keeps the address and instructions scrollable above the device code or the active editor.
fn login_details_window(
    details: Vec<Line<'static>>,
    fixed: Vec<Line<'static>>,
    room: usize,
    offset: usize,
    width: usize,
    copy_keys: Option<&str>,
) -> (Vec<Line<'static>>, Option<LoginScroll>) {
    let viewport = room.saturating_sub(fixed.len());
    let show_hint = details.len() > viewport && viewport > 1;
    let visible_rows = viewport - usize::from(show_hint);
    let max_offset = details.len().saturating_sub(visible_rows);
    let offset = offset.min(max_offset);
    let scroll = (visible_rows > 0 && max_offset > 0).then_some(LoginScroll {
        visible_rows,
        max_offset,
    });
    let mut rows = details
        .into_iter()
        .skip(offset)
        .take(visible_rows)
        .collect::<Vec<_>>();
    rows.extend(fixed);
    if show_hint {
        let hint = copy_keys
            .and_then(|keys| keys.split(" / ").next())
            .filter(|key| *key != "unbound")
            .map(|key| format!("↑↓ · {key} copy"))
            .filter(|hint| crate::tui::display_width(hint) <= width)
            .unwrap_or_else(|| "↑↓ scroll".to_owned());
        rows.push(styled_row("dim", text::clip_text(&hint, width)));
    }
    (rows, scroll)
}

/// A login panel title: the accent colour in bold, as pi renders every selector title.
fn accent_bold_row(title: impl Into<String>) -> Line<'static> {
    text::line(vec![text::span(
        super::theme::fg("accent").add_modifier(Modifier::BOLD),
        title.into(),
    )])
}

/// A login panel row in `token`'s foreground.
fn styled_row(token: &str, content: impl Into<String>) -> Line<'static> {
    text::line(vec![text::span(super::theme::fg(token), content.into())])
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

/// The provider list's title, from the mode it was opened in.
fn provider_picker_title(mode: LoginMode) -> &'static str {
    match mode {
        LoginMode::Login => "Select provider to configure:",
        LoginMode::Logout => "Select provider to logout:",
    }
}

/// One provider row: `→ name ✦ [type] • status`. The cursor and the name take the accent colour
/// on the selected row; the partner mark, the type and the status stay muted except a status that
/// names a different configured sign-in (warning) or a stored one (success).
fn provider_row(provider: &LoginProviderInfo, mode: LoginMode, selected: bool) -> Line<'static> {
    let name_token = if selected { "accent" } else { "text" };
    let mut spans = vec![
        text::span(
            super::theme::fg(name_token),
            if selected { "→ " } else { "  " },
        ),
        text::span(
            super::theme::fg(name_token),
            sanitize_single_line(&provider.name),
        ),
    ];
    if PREFERRED_PROVIDER_IDS.contains(&provider.id.as_str()) {
        spans.push(text::span(super::theme::fg("muted"), " ✦"));
    }
    spans.push(text::span(
        super::theme::fg("muted"),
        format!(
            " [{}]",
            provider_type_label(provider.auth_type, provider.subscription)
        ),
    ));
    if mode == LoginMode::Login
        && let Some((token, status)) = provider_status(provider)
    {
        spans.push(text::span(super::theme::fg(token), status));
    }
    text::line(spans)
}

/// The type of one sign-in: `subscription` for a partner account, `account` for a plain OAuth
/// account, and `API key` for a key.
fn provider_type_label(auth_type: LoginAuthType, subscription: bool) -> &'static str {
    match auth_type {
        LoginAuthType::ApiKey => "API key",
        LoginAuthType::OAuth if !subscription => "account",
        LoginAuthType::OAuth => "subscription",
    }
}

/// The themed suffix of a login provider row: ` • not configured`, ` ✓ configured`, ` ✓ env: NAME`,
/// or the warning that another sign-in type is the configured one.
fn provider_status(provider: &LoginProviderInfo) -> Option<(&'static str, String)> {
    let Some(status) = &provider.status else {
        return Some(("muted", " • not configured".to_owned()));
    };
    if status.auth_type != provider.auth_type {
        let label = provider_type_label(status.auth_type, provider.subscription);
        return Some(("warning", format!(" • {label} configured")));
    }
    Some((
        "success",
        format!(" ✓ {}", credential_source(&status.source)),
    ))
}

/// The word after a row's check mark: `configured` for a stored credential or an unreadable
/// source, `env: NAME` for the environment variable a key comes from, else the source itself.
fn credential_source(source: &str) -> String {
    if source.is_empty() || source == "OAuth" || source == "stored credential" {
        "configured".to_owned()
    } else if is_env_source(source) {
        format!("env: {source}")
    } else {
        sanitize_single_line(source)
    }
}

/// Whether `source` names one environment variable or a comma-separated list of them, the form
/// pi prints behind `env:`.
fn is_env_source(source: &str) -> bool {
    source.split(", ").all(|name| {
        let mut chars = name.chars();
        chars.next().is_some_and(|first| first.is_ascii_uppercase())
            && chars.all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_')
    })
}

/// The provider rows a query leaves: every row when the query is empty, else the fuzzy matches on
/// name, id, auth type, and type label, ranked by score and then by name.
fn filtered_provider_indices(items: &[LoginProviderInfo], query: &str) -> Vec<usize> {
    if query.is_empty() {
        return (0..items.len()).collect();
    }
    let mut matches = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            autocomplete_fuzzy_score(&provider_search_text(item), query)
                .map(|score| (score, item.name.to_lowercase(), index))
        })
        .collect::<Vec<_>>();
    matches.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    matches.into_iter().map(|(_, _, index)| index).collect()
}

/// The text a provider query searches.
fn provider_search_text(provider: &LoginProviderInfo) -> String {
    format!(
        "{} {} {} {}",
        provider.name,
        provider.id,
        provider.auth_type.as_str(),
        provider_type_label(provider.auth_type, provider.subscription)
    )
}

/// The row an empty provider list shows: the reason it is empty differs by mode, and a query that
/// matched nothing says so instead.
fn empty_provider_message(
    mode: LoginMode,
    items: &[LoginProviderInfo],
    query: &str,
) -> &'static str {
    if !items.is_empty() && !query.is_empty() {
        "No matching providers"
    } else {
        match mode {
            LoginMode::Login => "No providers available",
            LoginMode::Logout => "No providers logged in. Use /login first.",
        }
    }
}

/// One editable query row: pi's `> ` prompt, the query at its real cursor, and the reversed block
/// that marks the cursor.
fn query_row(query: &LineEditor) -> Line<'static> {
    let graphemes = query
        .query
        .graphemes(true)
        .map(sanitize_single_line)
        .collect::<Vec<_>>();
    let cursor = query.cursor.min(graphemes.len());
    let mut spans = vec![text::span(super::theme::fg("muted"), "> ")];
    let before = graphemes[..cursor].concat();
    if !before.is_empty() {
        spans.push(text::span(super::theme::fg("text"), before));
    }
    let at = graphemes
        .get(cursor)
        .cloned()
        .unwrap_or_else(|| " ".to_owned());
    spans.push(cursor_span(at));
    let after = graphemes.get(cursor + 1..).unwrap_or_default().concat();
    if !after.is_empty() {
        spans.push(text::span(super::theme::fg("text"), after));
    }
    text::line(spans)
}

/// One prompt row: pi's `> ` prompt, the answer at its real cursor, and the reversed block that
/// marks the edit position. A secret paints one bullet per character, so neither the row nor the
/// cursor position shows a character of the key.
fn prompt_row(active: &ActivePrompt, width: usize) -> Line<'static> {
    let prefix = if width > 2 { "> " } else { "" };
    prompt_row_with_prefix(active, width, prefix)
}

fn prompt_row_with_prefix(
    active: &ActivePrompt,
    width: usize,
    prefix: &'static str,
) -> Line<'static> {
    let mask = active.is_secret();
    let chars = active.chars.as_slice();
    let cursor = active.cursor.min(chars.len());
    let input_width = width.saturating_sub(prefix.len());
    let at = chars.get(cursor).map_or(' ', |ch| prompt_glyph(*ch, mask));
    let at = text::clip_text(&at.to_string(), input_width);
    let at = if crate::tui::display_width(&at) == 0 {
        " ".to_owned()
    } else {
        at
    };
    let mut available = input_width.saturating_sub(crate::tui::display_width(&at));
    let before = chars[..cursor]
        .iter()
        .map(|ch| prompt_glyph(*ch, mask))
        .collect::<String>();
    let mut start = before.len();
    for (index, grapheme) in before.grapheme_indices(true).rev() {
        let Some(remaining) = available.checked_sub(crate::tui::grapheme_width(grapheme)) else {
            break;
        };
        available = remaining;
        start = index;
    }
    let mut spans = vec![text::span(super::theme::fg("muted"), prefix)];
    if start < before.len() {
        spans.push(text::span(
            super::theme::fg("text"),
            before[start..].to_owned(),
        ));
    }
    spans.push(cursor_span(at));
    let after = chars
        .get(cursor + 1..)
        .unwrap_or_default()
        .iter()
        .map(|ch| prompt_glyph(*ch, mask))
        .collect::<String>();
    let after = text::clip_text(&after, available);
    if !after.is_empty() {
        spans.push(text::span(super::theme::fg("text"), after));
    }
    text::line(spans)
}

/// The one character a prompt row paints for `ch`.
fn prompt_glyph(ch: char, mask: bool) -> char {
    if mask {
        '•'
    } else if ch.is_control() {
        ' '
    } else {
        ch
    }
}

/// The reverse-video block that marks a query or prompt row's cursor.
fn cursor_span(text: String) -> Span<'static> {
    text::span(
        super::theme::fg("text").add_modifier(Modifier::REVERSED),
        text,
    )
}

/// The status line for a logout attempt, keeping the `/logout` receipt wording.
fn logout_status(name: &str, result: Result<bool>) -> String {
    match result {
        Ok(true) => format!(
            "Removed stored credentials for {name} · active sessions keep their current auth"
        ),
        Ok(false) => format!("No stored credential for {name}"),
        Err(error) => format!(
            "Could not remove credentials for {name}: {}",
            sanitize_terminal_text(&format!("{error:#}"))
        ),
    }
}

pub(super) fn provider_argument_suggestions(
    prefix: &str,
    remote: bool,
) -> Vec<PromptAutocompleteItem> {
    if remote {
        let items = crate::runtime::all_providers()
            .iter()
            .map(|provider| PromptAutocompleteItem {
                value: provider.id.to_owned(),
                label: provider.id.to_owned(),
                description: provider.name.to_owned(),
                is_directory: false,
            });
        return super::rank_prompt_autocomplete_items(prefix, items);
    }
    let providers = login_providers(None).unwrap_or_default();
    let mut seen = BTreeSet::new();
    let items = providers
        .into_iter()
        .filter(|provider| seen.insert(provider.id.clone()))
        .map(|provider| PromptAutocompleteItem {
            value: provider.id.clone(),
            label: provider.id.clone(),
            description: format!("{} · {}", provider.name, status_label(&provider)),
            is_directory: false,
        });
    super::rank_prompt_autocomplete_items(prefix, items)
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
            providers: Vec::new(),
        },
        provider: String::new(),
        worker: None,
        sign_in: None,
        details_offset: 0,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::{
        widgets::{equivalence, text},
        wrap_text,
    };

    fn handle_key(app: &mut App, key: KeyEvent) -> bool {
        super::handle_key(app, key, &PickerMouseHits::default())
    }

    /// The theme is process-wide and set once, so these tests take the same built-in theme as
    /// every other test instead of racing them to it.
    fn init_theme() {
        crate::tui::widgets::init_test_theme();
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
            sign_in: None,
            details_offset: 0,
        });
        let panel = text::to_ansi(
            &render_panel(&app, 80, usize::MAX)
                .expect("running login has a panel")
                .lines,
        );
        assert!(!panel.contains("sk-super-secret"));
        assert!(panel.contains("•••••••••••••••"));
        assert!(panel.contains("Enter OpenAI API key"));
    }

    #[test]
    fn provider_argument_suggestions_list_builtin_login_providers() {
        let items = super::provider_argument_suggestions("", true);
        assert!(items.iter().any(|item| item.value == "anthropic"));
        assert!(items.iter().any(|item| item.value == "openai-codex"));
        assert!(items.iter().any(|item| item.value == "radius"));
    }

    #[test]
    fn provider_status_label_reports_oauth_and_environment_sources() {
        let provider = LoginProviderInfo {
            id: "anthropic".to_owned(),
            name: "Anthropic".to_owned(),
            auth_type: LoginAuthType::OAuth,
            status: Some(crate::runtime::LoginCredentialStatus {
                auth_type: LoginAuthType::OAuth,
                source: "stored credential".to_owned(),
            }),
            subscription: true,
            login_label: None,
        };
        assert_eq!(status_label(&provider), "signed in (OAuth)");
        let provider = LoginProviderInfo {
            status: Some(crate::runtime::LoginCredentialStatus {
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
                mode: LoginMode::Login,
                items,
                ..
            }) if items.iter().all(|item| item.auth_type == LoginAuthType::OAuth)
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
        let first = crate::runtime::login_device_id_at(&path).expect("create device id");
        assert!(uuid::Uuid::parse_str(&first).is_ok());
        let data = crate::runtime::read_settings_value_at(&path).expect("parse settings");
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("// comment")
        );
        assert_eq!(data["deviceId"], first);
        assert_eq!(data["defaultProvider"], "anthropic");
        assert_eq!(data["compaction"]["enabled"], false);
        let second = crate::runtime::login_device_id_at(&path).expect("reuse device id");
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
            sign_in: None,
            details_offset: 0,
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

        app.login = Some(login_ui(Phase::Providers {
            mode: LoginMode::Login,
            items: vec![provider_item("radius", None)],
            selected: 0,
            query: LineEditor::default(),
        }));
        assert!(handle_paste(&mut app, "ra\r\ndius"));
        let Some(LoginUi {
            phase: Phase::Providers { query, .. },
            ..
        }) = &app.login
        else {
            panic!("the provider picker should remain active")
        };
        assert_eq!(query.query, "radius");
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
                text.push_str(&legacy_bold_accent("\nLogin\n"));
                for (index, option) in options.iter().enumerate() {
                    let marker = if index == *selected { "›" } else { " " };
                    let line = format!("{marker} {}", option.label);
                    if index == *selected {
                        text.push_str(&crate::tui::theme::foreground("text", &line));
                    } else {
                        text.push_str(&crate::tui::theme::foreground("muted", &line));
                    }
                    text.push('\n');
                    text.push_str(&crate::tui::theme::foreground(
                        "muted",
                        &format!("    {}", option.description),
                    ));
                    text.push('\n');
                }
            }
            Phase::Providers {
                mode,
                items,
                selected,
                query,
            } => {
                text.push('\n');
                text.push_str(&legacy_bold_accent(provider_picker_title(*mode)));
                text.push_str("\n\n");
                text.push_str(&legacy_query_row(query));
                text.push_str("\n\n");
                let visible = filtered_provider_indices(items, &query.query);
                if visible.is_empty() {
                    text.push_str(&crate::tui::theme::foreground(
                        "muted",
                        &format!("  {}", empty_provider_message(*mode, items, &query.query)),
                    ));
                    text.push('\n');
                } else {
                    let start = selected
                        .saturating_sub(PROVIDER_VISIBLE / 2)
                        .min(visible.len().saturating_sub(PROVIDER_VISIBLE));
                    for (position, index) in visible
                        .iter()
                        .enumerate()
                        .skip(start)
                        .take(PROVIDER_VISIBLE)
                    {
                        text.push_str(&legacy_provider_row(
                            &items[*index],
                            *mode,
                            position == *selected,
                        ));
                        text.push('\n');
                    }
                    if start > 0 || visible.len() > PROVIDER_VISIBLE {
                        text.push_str(&crate::tui::theme::foreground(
                            "muted",
                            &format!(
                                "  ({}/{})",
                                selected.saturating_add(1).min(visible.len()),
                                visible.len()
                            ),
                        ));
                        text.push('\n');
                    }
                }
            }
            Phase::Running {
                prompt,
                notices,
                status,
            } => {
                text.push('\n');
                text.push_str(&legacy_bold_accent(&format!(
                    "Login to {}",
                    sanitize_single_line(&login.provider)
                )));
                text.push('\n');
                for notice in notices {
                    text.push_str(&crate::tui::theme::foreground(notice.token, &notice.text));
                    text.push('\n');
                }
                text.push_str(&crate::tui::theme::foreground("muted", status));
                text.push('\n');
                if let Some(active) = prompt {
                    text.push_str(&crate::tui::theme::foreground(
                        "text",
                        active.prompt.message(),
                    ));
                    text.push('\n');
                    match &active.prompt {
                        LoginPrompt::Select { options, .. } => {
                            for (index, option) in options.iter().enumerate() {
                                let marker = if index == active.selected { "›" } else { " " };
                                text.push_str(&crate::tui::theme::foreground(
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
                            if active.chars.is_empty()
                                && let Some(placeholder) = prompt_placeholder(&active.prompt)
                            {
                                text.push_str(&crate::tui::theme::foreground(
                                    "muted",
                                    &format!("  e.g., {}", sanitize_single_line(placeholder)),
                                ));
                                text.push('\n');
                            }
                            text.push_str(&legacy_prompt_row(active));
                            text.push('\n');
                        }
                    }
                }
            }
        }
        Some(text)
    }

    /// The ANSI form of the accent, bold title row.
    fn legacy_bold_accent(text: &str) -> String {
        match crate::tui::theme::style_start(Some("accent"), None) {
            Some(sequence) => format!("{sequence}\x1b[1m{text}\x1b[0m"),
            None => format!("\x1b[1m{text}\x1b[0m"),
        }
    }

    /// The ANSI form of one reverse-video cursor cell in `token`'s colour.
    fn legacy_reversed(token: &str, text: &str) -> String {
        match crate::tui::theme::style_start(Some(token), None) {
            Some(sequence) => format!("{sequence}\x1b[7m{text}\x1b[0m"),
            None => format!("\x1b[7m{text}\x1b[0m"),
        }
    }

    /// The ANSI form of one provider row.
    fn legacy_provider_row(
        provider: &LoginProviderInfo,
        mode: LoginMode,
        selected: bool,
    ) -> String {
        let name_token = if selected { "accent" } else { "text" };
        let cursor = if selected { "→ " } else { "  " };
        let mut line =
            crate::tui::theme::foreground(name_token, &format!("{cursor}{}", provider.name));
        if PREFERRED_PROVIDER_IDS.contains(&provider.id.as_str()) {
            line.push_str(&crate::tui::theme::foreground("muted", " ✦"));
        }
        line.push_str(&crate::tui::theme::foreground(
            "muted",
            &format!(
                " [{}]",
                provider_type_label(provider.auth_type, provider.subscription)
            ),
        ));
        if mode == LoginMode::Login
            && let Some((token, status)) = provider_status(provider)
        {
            line.push_str(&crate::tui::theme::foreground(token, &status));
        }
        line
    }

    /// The ANSI form of one query row.
    fn legacy_query_row(query: &LineEditor) -> String {
        let graphemes = query
            .query
            .graphemes(true)
            .map(sanitize_single_line)
            .collect::<Vec<_>>();
        let cursor = query.cursor.min(graphemes.len());
        let mut line = crate::tui::theme::foreground("muted", "> ");
        let before = graphemes[..cursor].concat();
        if !before.is_empty() {
            line.push_str(&crate::tui::theme::foreground("text", &before));
        }
        let at = graphemes
            .get(cursor)
            .cloned()
            .unwrap_or_else(|| " ".to_owned());
        line.push_str(&legacy_reversed("text", &at));
        let after = graphemes.get(cursor + 1..).unwrap_or_default().concat();
        if !after.is_empty() {
            line.push_str(&crate::tui::theme::foreground("text", &after));
        }
        line
    }

    /// The ANSI form of one prompt row.
    fn legacy_prompt_row(active: &ActivePrompt) -> String {
        let mask = active.is_secret();
        let chars = active.chars.as_slice();
        let cursor = active.cursor.min(chars.len());
        let mut line = crate::tui::theme::foreground("muted", "> ");
        let before = chars[..cursor]
            .iter()
            .map(|ch| prompt_glyph(*ch, mask))
            .collect::<String>();
        if !before.is_empty() {
            line.push_str(&crate::tui::theme::foreground("text", &before));
        }
        let at = chars.get(cursor).map_or(' ', |ch| prompt_glyph(*ch, mask));
        line.push_str(&legacy_reversed("text", &at.to_string()));
        let after = chars
            .get(cursor + 1..)
            .unwrap_or_default()
            .iter()
            .map(|ch| prompt_glyph(*ch, mask))
            .collect::<String>();
        if !after.is_empty() {
            line.push_str(&crate::tui::theme::foreground("text", &after));
        }
        line
    }

    fn login_ui(phase: Phase) -> LoginUi {
        LoginUi {
            phase,
            provider: "OpenAI".to_owned(),
            worker: None,
            sign_in: None,
            details_offset: 0,
        }
    }

    fn login_app(phase: Phase) -> App {
        let mut app = App::new("OpenAI", None, "gpt", String::new(), None);
        app.login = Some(login_ui(phase));
        app
    }

    fn provider_item(
        name: &'static str,
        status: Option<crate::runtime::LoginCredentialStatus>,
    ) -> LoginProviderInfo {
        LoginProviderInfo {
            id: name.to_owned(),
            name: name.to_owned(),
            auth_type: LoginAuthType::OAuth,
            status,
            subscription: true,
            login_label: None,
        }
    }

    fn provider_with(
        id: &'static str,
        name: &'static str,
        auth_type: LoginAuthType,
        subscription: bool,
        status: Option<crate::runtime::LoginCredentialStatus>,
    ) -> LoginProviderInfo {
        LoginProviderInfo {
            id: id.to_owned(),
            name: name.to_owned(),
            auth_type,
            status,
            subscription,
            login_label: None,
        }
    }

    /// A stored credential of `auth_type`, the status a signed-in provider reports.
    fn stored_status(auth_type: LoginAuthType) -> Option<crate::runtime::LoginCredentialStatus> {
        Some(crate::runtime::LoginCredentialStatus {
            auth_type,
            source: "stored credential".to_owned(),
        })
    }

    /// A credential resolved from the environment variable `source`.
    fn env_status(
        source: &str,
        auth_type: LoginAuthType,
    ) -> Option<crate::runtime::LoginCredentialStatus> {
        Some(crate::runtime::LoginCredentialStatus {
            auth_type,
            source: source.to_owned(),
        })
    }

    fn notice(text: &str) -> NoticeLine {
        NoticeLine::new("muted", text)
    }

    fn login_app_with_notice(prompt: Option<ActivePrompt>, notice: LoginNotice) -> App {
        let mut sign_in = None;
        let mut notices = Vec::new();
        push_notice(&mut notices, &mut sign_in, notice);
        let mut app = login_app(Phase::Running {
            prompt,
            notices,
            status: "Waiting for authentication…".to_owned(),
        });
        app.login.as_mut().unwrap().sign_in = sign_in;
        app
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

        let provider_items = || {
            vec![
                provider_item("anthropic", stored_status(LoginAuthType::OAuth)),
                provider_item(
                    "openai",
                    env_status("OPENAI_API_KEY", LoginAuthType::ApiKey),
                ),
                provider_item("radius", None),
            ]
        };

        let providers = login_app(Phase::Providers {
            mode: LoginMode::Login,
            items: provider_items(),
            selected: 1,
            query: LineEditor::default(),
        });

        let filtered = login_app(Phase::Providers {
            mode: LoginMode::Login,
            items: provider_items(),
            selected: 0,
            query: LineEditor::at_end("rad"),
        });

        let mut paged = login_app(Phase::Providers {
            mode: LoginMode::Login,
            items: PROVIDER_NAMES
                .iter()
                .map(|name| provider_item(name, None))
                .collect(),
            selected: 11,
            query: LineEditor::default(),
        });
        paged.login.as_mut().expect("login").provider = "GitHub Enterprise".to_owned();

        let logout = login_app(Phase::Providers {
            mode: LoginMode::Logout,
            items: vec![
                provider_item("anthropic", stored_status(LoginAuthType::OAuth)),
                provider_with(
                    "openai",
                    "openai",
                    LoginAuthType::ApiKey,
                    false,
                    stored_status(LoginAuthType::ApiKey),
                ),
            ],
            selected: 1,
            query: LineEditor::default(),
        });

        let no_providers = login_app(Phase::Providers {
            mode: LoginMode::Login,
            items: Vec::new(),
            selected: 0,
            query: LineEditor::default(),
        });

        let no_logins = login_app(Phase::Providers {
            mode: LoginMode::Logout,
            items: Vec::new(),
            selected: 0,
            query: LineEditor::default(),
        });

        let no_matches = login_app(Phase::Providers {
            mode: LoginMode::Login,
            items: vec![provider_item("radius", None)],
            selected: 0,
            query: LineEditor::at_end("zzz"),
        });

        let select_option = |label: &str| crate::runtime::LoginPromptOption {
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
            ("provider list filtered", filtered),
            ("provider list paging", paged),
            ("provider list empty", no_providers),
            ("logout list", logout),
            ("logout list empty", no_logins),
            ("provider list without matches", no_matches),
            (
                "running select prompt",
                login_app(Phase::Running {
                    prompt: Some(select),
                    notices: vec![notice("Opening a browser tab…")],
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
                    notices: vec![notice("✓ Signed in to the account")],
                    status: "Login finished".to_owned(),
                }),
            ),
            (
                "running with an error notice",
                login_app(Phase::Running {
                    prompt: None,
                    notices: vec![
                        notice("✓ Token received"),
                        notice("✗ Could not store the credential"),
                    ],
                    status: "Login failed".to_owned(),
                }),
            ),
        ]
    }

    #[test]
    fn login_panel_paints_the_same_cells_as_the_ansi_rows() {
        init_theme();
        let fixtures = panel_fixtures();
        let expected_cases = fixtures.len() * PANEL_WIDTHS.len();
        let mut cases = 0;
        for (label, app) in fixtures {
            let legacy = legacy_render_panel(&app).expect("the fixture opens a login panel");
            let panel = render_panel(&app, usize::MAX, usize::MAX)
                .expect("the fixture opens a login panel");
            for width in PANEL_WIDTHS {
                equivalence::assert_same_rows(
                    &format!("login {label} width {width}"),
                    &text::wrap_ansi(&text::to_ansi(&panel.lines), width),
                    &wrap_text(&legacy, width),
                    width as u16,
                );
                cases += 1;
            }
        }
        assert_eq!(cases, expected_cases);
    }

    /// The visible text of one rendered row.
    fn row_text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    fn panel_rows(app: &App) -> Vec<String> {
        render_panel(app, 80, usize::MAX)
            .expect("the fixture opens a login panel")
            .lines
            .iter()
            .map(row_text)
            .collect()
    }

    #[test]
    fn provider_rows_show_one_line_with_status_and_the_preferred_mark() {
        init_theme();
        let configured = provider_item("anthropic", stored_status(LoginAuthType::OAuth));
        assert_eq!(
            row_text(&provider_row(&configured, LoginMode::Login, true)),
            "→ anthropic [subscription] ✓ configured"
        );

        let from_env = provider_with(
            "openai",
            "openai",
            LoginAuthType::ApiKey,
            false,
            env_status("OPENAI_API_KEY", LoginAuthType::ApiKey),
        );
        assert_eq!(
            row_text(&provider_row(&from_env, LoginMode::Login, false)),
            "  openai [API key] ✓ env: OPENAI_API_KEY"
        );

        let preferred = provider_item("radius", None);
        assert_eq!(
            row_text(&provider_row(&preferred, LoginMode::Login, false)),
            "  radius ✦ [subscription] • not configured"
        );

        let other_sign_in = provider_with(
            "anthropic",
            "anthropic",
            LoginAuthType::OAuth,
            true,
            env_status("ANTHROPIC_API_KEY", LoginAuthType::ApiKey),
        );
        assert_eq!(
            row_text(&provider_row(&other_sign_in, LoginMode::Login, false)),
            "  anthropic [subscription] • API key configured"
        );

        let logout = provider_item("anthropic", stored_status(LoginAuthType::OAuth));
        assert_eq!(
            row_text(&provider_row(&logout, LoginMode::Logout, false)),
            "  anthropic [subscription]"
        );
    }

    #[test]
    fn provider_query_filters_and_ranks_the_rows() {
        let items = vec![
            provider_item("anthropic", None),
            provider_item("radius", None),
            provider_with(
                "openrouter",
                "openrouter",
                LoginAuthType::OAuth,
                false,
                None,
            ),
            provider_with(
                "ghe",
                "GitHub Enterprise",
                LoginAuthType::ApiKey,
                false,
                None,
            ),
        ];
        assert_eq!(filtered_provider_indices(&items, ""), vec![0, 1, 2, 3]);
        assert_eq!(filtered_provider_indices(&items, "rad"), vec![1]);
        assert_eq!(filtered_provider_indices(&items, "router"), vec![2]);
        assert_eq!(filtered_provider_indices(&items, "ghe"), vec![3]);
        assert_eq!(
            filtered_provider_indices(&items, "subscription"),
            vec![1, 0]
        );
        assert_eq!(filtered_provider_indices(&items, "api key"), vec![3]);
        assert_eq!(
            filtered_provider_indices(&items, "zzz"),
            Vec::<usize>::new()
        );
    }

    #[test]
    fn provider_picker_edits_the_query_and_clamps_the_selection() {
        init_theme();
        let mut app = login_app(Phase::Providers {
            mode: LoginMode::Login,
            items: vec![
                provider_item("anthropic", None),
                provider_item("radius", None),
                provider_item("openrouter", None),
            ],
            selected: 2,
            query: LineEditor::default(),
        });
        for ch in "rad".chars() {
            assert!(handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)
            ));
        }
        let Some(LoginUi {
            phase:
                Phase::Providers {
                    items,
                    selected,
                    query,
                    ..
                },
            ..
        }) = &app.login
        else {
            panic!("the provider picker stays open while it is searched")
        };
        assert_eq!(query.query, "rad");
        assert_eq!(*selected, 0, "the selection follows the remaining row");
        assert_eq!(filtered_provider_indices(items, &query.query), vec![1]);

        assert!(handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)
        ));
        assert!(handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)
        ));
        assert!(handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)
        ));
        let Some(LoginUi {
            phase: Phase::Providers {
                selected, query, ..
            },
            ..
        }) = &app.login
        else {
            panic!("the backspaces keep the picker open")
        };
        assert_eq!(query.query, "");
        assert_eq!(*selected, 0);
        assert!(handle_key(
            &mut app,
            KeyEvent::new(KeyCode::End, KeyModifiers::NONE)
        ));
        assert!(handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)
        ));
        let Some(LoginUi {
            phase: Phase::Providers { selected, .. },
            ..
        }) = &app.login
        else {
            panic!("the picker stays open")
        };
        assert_eq!(*selected, 1);
    }

    #[test]
    fn provider_list_empty_states_name_the_mode_and_the_query() {
        init_theme();
        let login = login_app(Phase::Providers {
            mode: LoginMode::Login,
            items: Vec::new(),
            selected: 0,
            query: LineEditor::default(),
        });
        let rows = panel_rows(&login);
        assert!(
            rows.iter()
                .any(|row| row == "Select provider to configure:")
        );
        assert!(rows.iter().any(|row| row == "  No providers available"));

        let logout = login_app(Phase::Providers {
            mode: LoginMode::Logout,
            items: Vec::new(),
            selected: 0,
            query: LineEditor::default(),
        });
        let rows = panel_rows(&logout);
        assert!(rows.iter().any(|row| row == "Select provider to logout:"));
        assert!(
            rows.iter()
                .any(|row| row == "  No providers logged in. Use /login first.")
        );

        let no_matches = login_app(Phase::Providers {
            mode: LoginMode::Login,
            items: vec![provider_item("radius", None)],
            selected: 0,
            query: LineEditor::at_end("zzz"),
        });
        let rows = panel_rows(&no_matches);
        assert!(rows.iter().any(|row| row == "> zzz "));
        assert!(rows.iter().any(|row| row == "  No matching providers"));
    }

    #[test]
    fn bare_logout_opens_the_picker_and_named_logout_stays_with_commands() {
        init_theme();
        let mut app = App::new("OpenAI", None, "gpt", String::new(), None);
        assert!(!handle_login_command(&mut app, "/logout openai"));
        assert!(!handle_login_command(&mut app, "/logouts"));
        assert!(app.login.is_none());

        assert!(handle_login_command(&mut app, "  /logout  "));
        let Some(LoginUi {
            phase: Phase::Providers { mode, items, .. },
            ..
        }) = &app.login
        else {
            panic!("the bare /logout opens the provider list")
        };
        assert_eq!(*mode, LoginMode::Logout);
        assert!(items.iter().all(|item| {
            item.status.as_ref().is_some_and(|status| {
                status.source == "stored credential" && status.auth_type == item.auth_type
            })
        }));
        assert_eq!(
            app.status,
            "Select provider to logout · type to search · ↑/↓ select · Enter confirm · Esc cancel"
        );
    }

    #[test]
    fn remote_credentials_commands_leave_the_client_store_alone() {
        init_theme();
        let mut app = App::new("OpenAI", None, "gpt", String::new(), None);
        app.remote_access = Some(crate::client::RemoteAccess::Owner);
        for prompt in ["/login", "/logout"] {
            assert!(handle_login_command(&mut app, prompt));
            assert_eq!(app.status, "Provider credentials require host access");
            assert!(app.login.is_none());
        }
        app.status.clear();
        assert!(crate::tui::commands::handle_tui_logout_command(
            &mut app,
            "/logout openai"
        ));
        assert_eq!(app.status, "Provider credentials require host access");
    }

    #[tokio::test]
    async fn signed_out_remote_owner_can_open_login_and_a_grant_cannot() {
        let placeholder =
            serde_json::json!({"provider": "anthropic", "id": crate::runtime::SIGNED_OUT_MODEL_ID});
        let mut owner = App::new("Remote", None, "host model", String::new(), None);
        owner.remote_access = Some(crate::client::RemoteAccess::Owner);
        owner.remote_provider_auth = Some(RemoteProviderAuth::new(
            RemoteServerClient::new("http://127.0.0.1:1", "test-owner").unwrap(),
            Default::default(),
            Default::default(),
        ));
        owner.update_model_info(&placeholder);
        assert!(owner.needs_login && owner.login.is_some());
        handle_key(&mut owner, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        owner.update_model_info(&serde_json::json!({"provider": "openai", "id": "gpt-5"}));
        assert!(!owner.needs_login);
        assert_eq!(owner.current_model_value.as_deref(), Some("openai/gpt-5"));

        let mut guest = App::new("Remote", None, "host model", String::new(), None);
        guest.remote_access = Some(crate::client::RemoteAccess::Grant {
            grant_id: "guest".to_owned(),
            session_id: "session".to_owned(),
            permission: crate::client::RemoteGrantPermission::Full,
            expires_at_ms: None,
            participant_name: None,
        });
        guest.update_model_info(&placeholder);
        assert!(guest.needs_login && guest.login.is_none());
    }

    #[test]
    fn bare_logout_waits_for_the_open_login_to_finish() {
        let mut app = login_app(Phase::Running {
            prompt: None,
            notices: Vec::new(),
            status: String::new(),
        });
        assert!(handle_login_command(&mut app, "/logout"));
        assert_eq!(app.status, "Finish or cancel the current login first");
        assert!(matches!(
            app.login.as_ref().map(|login| &login.phase),
            Some(Phase::Running { .. })
        ));
    }

    #[tokio::test]
    async fn login_failure_wraps_in_the_transcript_and_preserves_the_draft() {
        init_theme();
        let draft = "Keep this draft";
        let mut app = App::new("Vanora API", None, "model", draft.to_owned(), None);
        spawn_worker(
            &mut app,
            "Vanora API",
            AuthOperation::Login,
            "Starting login…",
            |events, _, _| async move {
                let error = "decode Vanora API /v1/config response: error decoding response body";
                let _ = events.send(LoginEvent::Finished(Box::new(LoginCompletion {
                    outcome: None,
                    models: Vec::new(),
                    error: Some(error.to_owned()),
                    refresh_error: None,
                })));
            },
        );
        let worker = app.login.as_mut().unwrap().worker.as_mut().unwrap();
        (&mut worker.task).await.unwrap();
        poll(&mut app);

        assert!(app.login.is_none());
        assert!(app.status.is_empty());
        assert_eq!(app.expanded_prompt(), draft);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(50, 20)).unwrap();
        let mut frame = terminal.get_frame();
        let drawn = crate::tui::draw(&app, &[], 0, &mut frame, crate::tui::ImageProtocol::Off);
        let band_row = drawn.band.unwrap().0;
        let input_row = drawn.editor_input.unwrap().first_row;
        let buffer = frame.buffer_mut();
        let text_at = |row| {
            (0..50)
                .map(|column| buffer[(column, row)].symbol())
                .collect::<String>()
        };
        let output = (0..band_row).map(text_at).collect::<Vec<_>>().join(" ");
        let output = output.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            output.contains("Login to Vanora API failed: decode Vanora API /v1/config response: error decoding response body"),
            "{output}"
        );
        let input = text_at(input_row);
        assert!(input.contains(draft), "{input}");
        assert!(!input.contains("failed"), "{input}");
    }

    #[test]
    fn logout_status_reports_the_stored_credential_removal() {
        assert_eq!(
            logout_status("Anthropic", Ok(true)),
            "Removed stored credentials for Anthropic · active sessions keep their current auth"
        );
        assert_eq!(
            logout_status("Anthropic", Ok(false)),
            "No stored credential for Anthropic"
        );
        let error = logout_status(
            "Anthropic",
            Err(anyhow::anyhow!("auth store is unreadable")),
        );
        assert!(
            error.starts_with("Could not remove credentials for Anthropic: "),
            "{error}"
        );
        assert!(error.contains("auth store is unreadable"), "{error}");
    }

    #[test]
    fn login_title_names_the_provider_in_accent_bold() {
        init_theme();
        let mut app = login_app(Phase::Running {
            prompt: None,
            notices: Vec::new(),
            status: "Waiting for authentication…".to_owned(),
        });
        app.login.as_mut().expect("login").provider = "GitHub Copilot".to_owned();
        let panel = render_panel(&app, 80, usize::MAX).expect("the running login has a panel");
        let title = panel
            .lines
            .iter()
            .find(|line| row_text(line) == "Login to GitHub Copilot")
            .expect("the title row names the provider");
        assert_eq!(title.spans.len(), 1);
        assert_eq!(
            title.spans[0].style,
            crate::tui::theme::fg("accent").add_modifier(Modifier::BOLD)
        );
    }

    #[test]
    fn the_auth_url_notice_adds_the_open_and_copy_hint() {
        init_theme();
        let url = "https://example.com/device";
        let app = login_app_with_notice(
            None,
            LoginNotice::AuthUrl {
                url: url.to_owned(),
                instructions: Some("Paste the code from the browser.".to_owned()),
            },
        );
        let panel = render_panel(&app, 80, usize::MAX).unwrap();
        assert_eq!(row_text(&panel.lines[2]), "Open this URL to sign in:");
        assert_eq!(crate::tui::line_text(&panel.lines[3]), format!("  {url}"));
        assert!(row_text(&panel.lines[3]).contains(&format!("\x1b]8;;{url}")));
        assert_eq!(row_text(&panel.lines[4]), url_hint("Ctrl+X"));
        assert_eq!(
            row_text(&panel.lines[5]),
            "Paste the code from the browser."
        );
    }

    #[test]
    fn a_short_provider_picker_follows_navigation_and_hit_tests_the_visible_rows() {
        use crate::tui::input::{PickerMouseEvent, handle_picker_mouse};
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

        init_theme();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        for mode in [LoginMode::Login, LoginMode::Logout] {
            let items = (0..18)
                .map(|index| LoginProviderInfo {
                    name: format!("Provider {index:02}"),
                    id: format!("provider-{index:02}"),
                    ..provider_item("", stored_status(LoginAuthType::OAuth))
                })
                .collect();
            let mut app = login_app(Phase::Providers {
                mode,
                items,
                selected: 0,
                query: LineEditor::default(),
            });
            let height = 15;
            let backend = ratatui::backend::TestBackend::new(64, height);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            let mut render = |app: &App, selected| {
                let mut frame = terminal.get_frame();
                let drawn =
                    crate::tui::draw(app, &[], 0, &mut frame, crate::tui::ImageProtocol::Off);
                let (row, _) = drawn
                    .picker
                    .items
                    .iter()
                    .find(|(_, hit)| hit.target == PickerMouseTarget::Login && hit.item == selected)
                    .expect("the selected provider has a painted row");
                let buffer = frame.buffer_mut();
                let text = (0..64)
                    .map(|column| buffer[(column, *row)].symbol())
                    .collect::<String>();
                assert!(
                    text.contains(&format!("→ Provider {selected:02}")),
                    "{text}"
                );
                drawn.picker
            };
            let mut hits = render(&app, 0);
            let page = hits.items.len();
            assert!((2..10).contains(&page));
            assert!(super::handle_key(&mut app, key(KeyCode::PageDown), &hits));
            for selected in page..18 {
                hits = render(&app, selected);
                if selected < 17 {
                    assert!(super::handle_key(&mut app, key(KeyCode::Down), &hits));
                }
            }
            let mouse = |kind, row| MouseEvent {
                kind,
                row,
                column: 2,
                modifiers: KeyModifiers::NONE,
            };
            let PickerMouseEvent::Key(scroll) = handle_picker_mouse(
                &mut app,
                &hits,
                mouse(MouseEventKind::ScrollUp, hits.panels[0].first),
            ) else {
                panic!("the provider picker should consume the wheel");
            };
            assert!(super::handle_key(&mut app, scroll, &hits));
            hits = render(&app, 16);
            let (row, item) = hits.items.iter().find(|(_, hit)| hit.item != 16).unwrap();
            let click = mouse(MouseEventKind::Down(MouseButton::Left), *row);
            assert!(matches!(
                handle_picker_mouse(&mut app, &hits, click),
                PickerMouseEvent::Handled
            ));
            let selected = item.item;
            hits = render(&app, selected);
            let (row, _) = hits
                .items
                .iter()
                .find(|(_, hit)| hit.item == selected)
                .unwrap();
            assert!(matches!(
                handle_picker_mouse(&mut app, &hits, mouse(MouseEventKind::Down(MouseButton::Left), *row)),
                PickerMouseEvent::Key(event) if event.code == KeyCode::Enter
            ));
        }
    }

    #[test]
    fn the_login_frame_wraps_long_oauth_urls_and_keeps_the_full_link_target() {
        init_theme();
        let url = format!(
            "https://example.com/oauth/authorize?state={}&redirect_uri=https%3A%2F%2Fexample.com",
            "abc123".repeat(20)
        );
        let mut app = login_app_with_notice(
            None,
            LoginNotice::AuthUrl {
                url: url.clone(),
                instructions: None,
            },
        );
        for width in [40, 80] {
            let backend = ratatui::backend::TestBackend::new(width, 24);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            let mut frame = terminal.get_frame();
            let drawn = crate::tui::draw(&app, &[], 0, &mut frame, crate::tui::ImageProtocol::Off);
            let buffer = frame.buffer_mut();
            assert!(drawn.hyperlinks.len() > 1);
            let visible_url = drawn
                .hyperlinks
                .iter()
                .map(|link| {
                    assert_eq!(link.url, url);
                    let cell = &buffer[(link.start_col, link.row)];
                    crate::tui::line_text(&Line::from(cell.symbol()))
                })
                .collect::<String>();
            assert_eq!(visible_url, url);
        }
        let ctrl_x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
        assert!(handle_key_with_copier(
            &mut app,
            ctrl_x,
            &PickerMouseHits::default(),
            |copied| {
                assert_eq!(copied, url);
                "Copied sign-in URL".to_owned()
            }
        ));
        assert_eq!(app.status, "Copied sign-in URL");
    }

    #[tokio::test]
    async fn a_short_login_frame_keeps_long_callback_input_masked_and_editable() {
        init_theme();
        let authorize = format!("https://example.com/authorize?state={}", "x".repeat(800));
        let callback = format!(
            "http://localhost:1455/auth/callback?code={}&state=example-state",
            "abcd".repeat(50)
        );
        let mut app = login_app_with_notice(
            Some(ActivePrompt::new(
                7,
                LoginPrompt::ManualCode {
                    message: "Paste the final redirect URL from your browser".to_owned(),
                    placeholder: None,
                },
            )),
            LoginNotice::AuthUrl {
                url: authorize.clone(),
                instructions: None,
            },
        );
        let (_events, events) = mpsc::unbounded_channel();
        let (inputs, mut answers) = mpsc::unbounded_channel();
        app.login.as_mut().unwrap().worker = Some(LoginWorker {
            operation: AuthOperation::Login,
            cancel: CancellationToken::new(),
            task: tokio::spawn(std::future::pending()),
            events,
            inputs,
        });

        assert!(handle_paste(&mut app, &callback));
        for (width, height) in [(24, 8), (24, 10), (32, 12), (40, 16)] {
            let backend = ratatui::backend::TestBackend::new(width, height);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            let mut frame = terminal.get_frame();
            let drawn = crate::tui::draw(&app, &[], 0, &mut frame, crate::tui::ImageProtocol::Off);
            assert_eq!(drawn.hyperlinks[0].url, authorize);
            assert!(drawn.picker.login_scroll.is_some());
            let buffer = frame.buffer_mut();
            assert!(
                (0..height).any(|row| (1..width).any(|column| {
                    let cursor = &buffer[(column, row)];
                    cursor.symbol() == " "
                        && cursor.modifier.contains(Modifier::REVERSED)
                        && buffer[(column - 1, row)].symbol() == "•"
                })),
                "{width}×{height}"
            );
            assert!(super::handle_key(
                &mut app,
                KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
                &drawn.picker,
            ));
        }

        assert!(handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
        ));
        let answer = answers.try_recv().unwrap();
        assert_eq!(answer.id, 7);
        assert_eq!(answer.value, callback);
    }

    #[test]
    fn a_short_device_login_scrolls_the_full_url_and_keeps_the_code_visible() {
        use crate::tui::input::{PickerMouseEvent, handle_picker_mouse};
        use crossterm::event::{MouseEvent, MouseEventKind};

        init_theme();
        let url = format!(
            "https://example.com/device?state={}&last=1",
            "abc".repeat(25)
        );
        let code = "ABCD-EFGH";
        let mut app = login_app_with_notice(
            None,
            LoginNotice::DeviceCode {
                user_code: code.to_owned(),
                verification_uri: url.clone(),
                expires_in_seconds: Some(600),
            },
        );
        let (width, height) = (22, 10);
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let mut render = |app: &App| {
            let mut frame = terminal.get_frame();
            let drawn = crate::tui::draw(app, &[], 0, &mut frame, crate::tui::ImageProtocol::Off);
            let buffer = frame.buffer_mut();
            assert!((0..height).any(|row| {
                (0..width)
                    .map(|col| buffer[(col, row)].symbol())
                    .collect::<String>()
                    .contains(code)
            }));
            let parts = drawn
                .hyperlinks
                .iter()
                .map(|link| {
                    assert_eq!(link.url, url);
                    crate::tui::line_text(&Line::from(buffer[(link.start_col, link.row)].symbol()))
                })
                .collect::<Vec<_>>();
            (parts, drawn)
        };

        let (first, mut drawn) = render(&app);
        let mut reconstructed = first.concat();
        assert!(url.starts_with(&reconstructed) && reconstructed.len() < url.len());
        for _ in 0..url.len() {
            if reconstructed.len() >= url.len() {
                break;
            }
            let link = &drawn.hyperlinks[0];
            let wheel = MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: link.start_col,
                row: link.row,
                modifiers: KeyModifiers::NONE,
            };
            let PickerMouseEvent::Key(key) = handle_picker_mouse(&mut app, &drawn.picker, wheel)
            else {
                panic!("the login panel should receive the wheel");
            };
            assert!(super::handle_key(&mut app, key, &drawn.picker));
            let (parts, next) = render(&app);
            reconstructed.push_str(parts.last().expect("the next URL fragment"));
            drawn = next;
        }
        assert_eq!(reconstructed, url);
        assert!(handle_key_with_copier(
            &mut app,
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
            &drawn.picker,
            |copied| {
                assert_eq!(copied, url);
                "Copied verification URL".to_owned()
            }
        ));
        assert_eq!(app.status, "Copied verification URL");
    }

    #[tokio::test]
    async fn a_compact_device_login_keeps_the_link_and_frame_intact() {
        init_theme();
        let url = "https://auth.vanora.dev/realms/vanora/device";
        let code = "ABCD-EFGH";
        let mut app = App::new("Vanora API", None, "model", String::new(), None);
        let (sent, received) = tokio::sync::oneshot::channel();
        spawn_worker(
            &mut app,
            "Vanora API",
            AuthOperation::Login,
            "Starting login…",
            move |events, _, _| async move {
                let _ = events.send(LoginEvent::Notice(LoginNotice::DeviceCode {
                    user_code: code.to_owned(),
                    verification_uri: url.to_owned(),
                    expires_in_seconds: Some(600),
                }));
                let _ = sent.send(());
                std::future::pending().await
            },
        );
        received.await.unwrap();
        poll(&mut app);

        for (width, height, framed) in [
            (80, 18, true),
            (58, 14, true),
            (58, 8, false),
            (58, 7, false),
        ] {
            let backend = ratatui::backend::TestBackend::new(width, height);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            let mut frame = terminal.get_frame();
            let drawn = crate::tui::draw(&app, &[], 0, &mut frame, crate::tui::ImageProtocol::Off);
            let buffer = frame.buffer_mut();
            let row_text = |row| {
                (0..width)
                    .map(|column| buffer[(column, row)].symbol())
                    .collect::<String>()
            };
            let screen = (0..height).map(row_text).collect::<Vec<_>>().join("\n");
            assert!(screen.contains(code), "{width}×{height}\n{screen}");
            assert!(!screen.contains("Starting login"), "{screen}");
            if height > 7 {
                let [link] = drawn.hyperlinks.as_slice() else {
                    panic!("expected one link at {width}×{height}\n{screen}");
                };
                assert_eq!(link.url, url);
                assert_eq!(usize::from(link.end_col - link.start_col + 1), url.len());
            }
            let panel = drawn
                .picker
                .panels
                .iter()
                .find(|panel| panel.target == PickerMouseTarget::Login)
                .unwrap();
            if framed {
                assert!(row_text(panel.first).trim().starts_with('╭'), "{screen}");
                assert!(row_text(panel.last).trim().ends_with('╯'), "{screen}");
                for row in panel.first + 1..panel.last {
                    let rail = row_text(row);
                    assert!(
                        rail.trim().starts_with('│') && rail.trim().ends_with('│'),
                        "{screen}"
                    );
                }
            } else {
                assert!(!row_text(panel.first).trim().starts_with('╭'), "{screen}");
            }
        }
    }

    #[test]
    fn a_short_credential_prompt_keeps_the_full_help_link_readable() {
        use crate::protocol::provider_auth::LoginInfoLink;

        init_theme();
        let url = "https://example.com/guides/credential-providers/setting-up/help-last";
        let width = 20;
        let tail = &url[(url.len() - 1) / width * width..];
        let mut prompt = ActivePrompt::new(1, LoginPrompt::text("Project ID"));
        for ch in "example-id".chars() {
            prompt.insert(ch);
        }
        let mut app = login_app_with_notice(
            Some(prompt),
            LoginNotice::Info {
                message: "Set up your credentials.".to_owned(),
                links: vec![LoginInfoLink {
                    label: Some("Credential setup".to_owned()),
                    url: url.to_owned(),
                }],
            },
        );
        let mut saw_link_tail = false;
        for _ in 0..url.len() {
            let panel = render_panel(&app, width, 4).unwrap();
            assert!(
                panel
                    .lines
                    .iter()
                    .any(|line| row_text(line).contains("example-id"))
            );
            if panel.lines.iter().any(|line| {
                row_text(line).contains(&format!("\x1b]8;;{url}"))
                    && crate::tui::line_text(line) == tail
            }) {
                saw_link_tail = true;
                break;
            }
            let hits = PickerMouseHits {
                login_scroll: panel.scroll,
                ..Default::default()
            };
            assert!(hits.login_scroll.is_some());
            assert!(super::handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
                &hits
            ));
        }
        assert!(saw_link_tail, "the whole help URL is scrollable");
    }

    #[test]
    fn masked_prompt_marks_the_real_edit_position() {
        init_theme();
        let mut active = ActivePrompt::new(1, LoginPrompt::secret("Enter key"));
        for ch in "sk-secret".chars() {
            active.insert(ch);
        }
        active.cursor = 3;
        let row = prompt_row(&active, 80);
        let spans = row
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<Vec<_>>();
        assert_eq!(spans, vec!["> ", "•••", "•", "•••••"]);
        assert!(
            row.spans[2].style.add_modifier.contains(Modifier::REVERSED),
            "the cursor sits on the third character"
        );
        assert!(!row_text(&row).contains("sk-"));

        active.cursor = active.chars.len();
        let row = prompt_row(&active, 80);
        assert_eq!(row_text(&row), "> ••••••••• ");
        assert!(
            row.spans
                .last()
                .expect("the cursor span")
                .style
                .add_modifier
                .contains(Modifier::REVERSED),
            "past the end the cursor is a reversed space"
        );
        assert!(!row_text(&row).contains("sk-"));
    }

    #[test]
    fn ctrl_x_copies_the_displayed_oauth_authorization_url() {
        init_theme();
        let url = "https://example.com/oauth/authorize?state=abc";
        let mut app = login_app_with_notice(
            None,
            LoginNotice::AuthUrl {
                url: url.to_owned(),
                instructions: Some("Sign in in your browser.".to_owned()),
            },
        );
        let ctrl_x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
        let mut copied = None;
        assert!(handle_key_with_copier(
            &mut app,
            ctrl_x,
            &PickerMouseHits::default(),
            |text| {
                copied = Some(text.to_owned());
                "Copied sign-in URL".to_owned()
            }
        ));
        assert_eq!(copied.as_deref(), Some(url));
        assert_eq!(app.status, "Copied sign-in URL");
        assert!(app.login.is_some(), "copying the URL keeps login open");

        // Also works while a manual-code prompt is visible below the OAuth URL.
        if let Some(LoginUi {
            phase: Phase::Running { prompt, .. },
            ..
        }) = app.login.as_mut()
        {
            *prompt = Some(ActivePrompt::new(
                1,
                LoginPrompt::ManualCode {
                    message: "Paste code".to_owned(),
                    placeholder: None,
                },
            ));
        }
        let mut copied_with_prompt = None;
        assert!(handle_key_with_copier(
            &mut app,
            ctrl_x,
            &PickerMouseHits::default(),
            |text| {
                copied_with_prompt = Some(text.to_owned());
                "Copied sign-in URL".to_owned()
            }
        ));
        assert_eq!(copied_with_prompt.as_deref(), Some(url));

        // Without an OAuth URL notice, Ctrl+X does not invoke copy.
        let mut without_url = login_app(Phase::Running {
            prompt: None,
            notices: vec![notice("Waiting for authentication…")],
            status: "Waiting".to_owned(),
        });
        let mut invoked = false;
        assert!(handle_key_with_copier(
            &mut without_url,
            ctrl_x,
            &PickerMouseHits::default(),
            |_| {
                invoked = true;
                String::new()
            }
        ));
        assert!(!invoked);
    }

    #[test]
    fn ctrl_x_copies_the_oauth_url_and_renders_inline_feedback() {
        init_theme();
        let url = "https://example.com/oauth/authorize?state=copy";
        let mut app = login_app_with_notice(
            None,
            LoginNotice::AuthUrl {
                url: url.to_owned(),
                instructions: None,
            },
        );
        let ctrl_x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
        let mut copied = None;
        assert!(handle_key_with_copier(
            &mut app,
            ctrl_x,
            &PickerMouseHits::default(),
            |text| {
                copied = Some(text.to_owned());
                "Copied sign-in URL".to_owned()
            }
        ));
        assert_eq!(copied.as_deref(), Some(url));
        assert!(app.login.is_some(), "Ctrl+X must not cancel login");

        let panel = render_panel(&app, 80, usize::MAX).expect("login panel");
        let feedback = panel
            .lines
            .iter()
            .find(|line| row_text(line) == "Copied URL to clipboard")
            .expect("inline copy feedback row");
        assert_eq!(feedback.spans[0].style, crate::tui::theme::fg("success"));
    }

    #[test]
    fn enter_on_device_code_copies_the_code_and_opens_the_verification_url() {
        init_theme();
        let url = "https://example.com/device";
        let code = "WXYZ-1234";
        let mut app = login_app_with_notice(
            None,
            LoginNotice::DeviceCode {
                user_code: code.to_owned(),
                verification_uri: url.to_owned(),
                expires_in_seconds: Some(300),
            },
        );
        let mut copied = None;
        let mut opened = None;
        assert!(handle_key_with_actions(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &PickerMouseHits::default(),
            |app, subject, value| {
                copied = Some((subject.to_owned(), value.to_owned()));
                app.status = format!("Copied {subject}");
                true
            },
            |target| opened = Some(target.to_owned()),
        ));
        assert_eq!(copied, Some(("device code".to_owned(), code.to_owned())));
        assert_eq!(opened.as_deref(), Some(url));
        assert_eq!(app.status, "Copied device code");

        let panel = render_panel(&app, 80, usize::MAX).expect("login panel");
        let feedback = panel
            .lines
            .iter()
            .find(|line| row_text(line) == "Copied device code to clipboard")
            .expect("inline device code copy feedback");
        assert_eq!(feedback.spans[0].style, crate::tui::theme::fg("success"));

        // Ctrl+X still copies the verification URL.
        let mut copied_url = None;
        assert!(handle_key_with_copier(
            &mut app,
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
            &PickerMouseHits::default(),
            |value| {
                copied_url = Some(value.to_owned());
                "Copied sign-in URL".to_owned()
            }
        ));
        assert_eq!(copied_url.as_deref(), Some(url));
    }

    #[test]
    fn login_model_after_auth_keeps_the_current_provider_model() {
        assert_eq!(
            login_model_after_auth(Some("openai/gpt-5"), "openai", []),
            Some("openai/gpt-5".to_owned())
        );
        assert_eq!(
            login_model_after_auth(Some("anthropic/claude"), "openai", [("openai", "gpt-5")],),
            Some("openai/gpt-5".to_owned())
        );
        assert_eq!(
            login_model_after_auth(None, "openai", [("anthropic", "claude")]),
            None
        );
    }

    #[test]
    fn successful_login_reapplies_the_current_model_without_needs_login() {
        let mut app = App::new("OpenAI", None, "gpt", String::new(), None);
        app.current_model_value = Some("openai/gpt-5".to_owned());
        app.needs_login = false;
        finish(
            &mut app,
            "openai",
            LoginCompletion {
                outcome: Some(LoginOutcome {
                    provider_id: "openai".to_owned(),
                    provider_name: "OpenAI".to_owned(),
                    auth_type: LoginAuthType::ApiKey,
                }),
                models: Vec::new(),
                error: None,
                refresh_error: None,
            },
        );
        assert_eq!(app.pending_login_model.as_deref(), Some("openai/gpt-5"));
        assert!(app.status.contains("Logged in to OpenAI"), "{}", app.status);
    }
}
