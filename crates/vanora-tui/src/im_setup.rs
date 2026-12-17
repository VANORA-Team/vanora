//! `/im` manages chat connections and pairs new accounts by direct message.
//! Platform details, credential checks, the pairing gate and configuration writes
//! live in `vanora_core::im::setup`.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    time::{Duration, Instant},
};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{style::Modifier, text::Line};
use tokio::sync::oneshot;
use unicode_segmentation::UnicodeSegmentation;
use vanora_core::im::setup::{
    self, Existing, Field, FieldKind, PLATFORMS, Platform, Probe, ProbeEvent, Saved, SecretStorage,
    SetupPlan, Verified,
};
use vanora_core::runtime::plugins::ImSetupGuide;

use super::{
    App, LineEditor, PromptAutocompleteItem, clear_submitted_command, display_width,
    normalize_bracketed_paste, sanitize_single_line, sanitize_terminal_text, theme, widgets::text,
};

/// Log lines the pairing step keeps from the adapter.
const MAX_LOG_LINES: usize = 4;
const STATUS_INTERVAL: Duration = Duration::from_secs(2);
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

type ChannelStatus = BTreeMap<String, String>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Control {
    Status,
    Apply,
    DisconnectForPairing,
}

struct PendingControl {
    action: Control,
    result: oneshot::Receiver<Result<ChannelStatus, String>>,
}

pub(crate) struct ImSetupUi {
    pub(crate) controller: Option<(crate::run::ImControl, Option<PathBuf>)>,
    config_path: PathBuf,
    existing: Existing,
    platform: Option<&'static Platform>,
    step: Step,
    form: Vec<FieldInput>,
    focus: usize,
    form_error: Option<String>,
    verified: Option<Verified>,
    pairing: Option<Pairing>,
    /// Set only after a requested re-pair has disconnected the saved account.
    re_pair: bool,
    /// Owners paired in this run, in the order they paired.
    owners: Vec<PairedOwner>,
    storage: SecretStorage,
    saved: Option<Saved>,
    channels: ChannelStatus,
    pending: Option<PendingControl>,
    last_refresh: Option<Instant>,
    control_error: Option<String>,
    status_error: Option<String>,
    /// Text a key asked to copy; the event loop owns the clipboard.
    copy_request: Option<(String, &'static str)>,
    /// The opted-in package setup guide for the "Create bot" step.
    guide: GuideState,
    opened: Instant,
}

enum Step {
    Platform {
        selected: usize,
    },
    Guide {
        from_form: bool,
    },
    Credentials,
    Checking {
        result: oneshot::Receiver<Result<Verified, String>>,
    },
    CheckFailed {
        message: String,
    },
    Pair,
    Review {
        error: Option<String>,
    },
    Disconnecting,
}

struct FieldInput {
    field: &'static Field,
    input: LineEditor,
    /// Where the pre-filled value came from.
    source: Option<&'static str>,
}

/// Edits a field without sending removed text to the shared kill ring.
fn edit_field_key(input: &mut LineEditor, key: &KeyEvent) -> bool {
    match key.code {
        KeyCode::Backspace => return input.delete_backward(),
        KeyCode::Delete => return input.delete_forward(),
        KeyCode::Left => input.move_left(),
        KeyCode::Right => input.move_right(),
        KeyCode::Home => input.set_cursor(0),
        KeyCode::End => input.set_cursor(input.as_str().graphemes(true).count()),
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            return input.delete_to_start();
        }
        KeyCode::Char(ch)
            if !ch.is_control()
                && !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            input.insert(ch.encode_utf8(&mut [0; 4]));
            return true;
        }
        _ => {}
    }
    false
}

struct Pairing {
    probe: Option<Probe>,
    code: String,
    instance: Option<String>,
    state: PairState,
    log: Vec<String>,
    hint: Option<&'static str>,
    manual: Option<LineEditor>,
    manual_error: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
enum PairState {
    Starting,
    Waiting,
    Confirming,
    Stopped(String),
}

struct PairedOwner {
    entry: String,
    name: Option<String>,
}

/// Parse `/im [platform] [--guide <plugin-id>]` and open the panel. Returns false when
/// `prompt` is not this command.
///
/// The optional `--guide` names an installed plugin package whose manifest declares a
/// setup guide for the chosen platform. Without it, or when the platform is omitted,
/// the panel keeps its native instructions and reads no package.
pub(super) fn handle_command(app: &mut App, prompt: &str) -> bool {
    let trimmed = prompt.trim();
    let Some(argument) = trimmed.strip_prefix("/im") else {
        return false;
    };
    if !argument.is_empty() && !argument.starts_with(char::is_whitespace) {
        return false;
    }
    clear_submitted_command(app, prompt);
    if app.login.is_some() {
        app.status = "Finish or cancel the current login first".to_owned();
        return true;
    }
    if app.im_setup.is_some() {
        app.status = "The IM setup is already open".to_owned();
        return true;
    }
    let ImArguments { platform, guide } = match parse_im_arguments(argument.trim()) {
        Ok(arguments) => arguments,
        Err(message) => {
            app.status = message;
            return true;
        }
    };
    let platform = match platform.as_deref() {
        None => None,
        Some(key) => match setup::platform(key) {
            Some(platform) => Some(platform),
            None => {
                app.status = format!(
                    "Unknown chat app {:?}. Choose one of: {}",
                    sanitize_single_line(key),
                    platform_keys()
                );
                return true;
            }
        },
    };
    if let (Some(plugin), None) = (&guide, platform) {
        app.status = format!(
            "Name the chat app for the guide of plugin {plugin}: /im <platform> --guide {plugin}"
        );
        return true;
    }
    open(
        app,
        vanora_core::im::ImConfig::default_path(),
        platform,
        guide,
    );
    true
}

/// What `/im` was asked to open.
struct ImArguments {
    platform: Option<String>,
    /// The plugin package whose `resources.imSetupGuides` text the panel shows.
    guide: Option<String>,
}

/// Split `/im` arguments into an optional platform and an optional `--guide <plugin-id>`.
///
/// The grammar is literal: `/im`, `/im <platform>`, or `/im <platform> --guide
/// <plugin-id>`. Anything else is rejected, so nothing in the prompt can turn an
/// ordinary `/im` into a package read.
fn parse_im_arguments(argument: &str) -> Result<ImArguments, String> {
    let usage = "Use /im [platform] or /im <platform> --guide <plugin-id>";
    let words: Vec<&str> = argument.split_whitespace().collect();
    match words.as_slice() {
        [] => {}
        [platform] if !platform.starts_with("--") => {
            return Ok(ImArguments {
                platform: Some((*platform).to_owned()),
                guide: None,
            });
        }
        [platform, "--guide", id] if !platform.starts_with("--") => {
            if vanora_core::runtime::plugins::validate_package_id(id).is_err() {
                return Err(format!(
                    "Invalid plugin id {:?}: use the id shown by `vanora plugin list`",
                    sanitize_single_line(id)
                ));
            }
            return Ok(ImArguments {
                platform: Some((*platform).to_owned()),
                guide: Some((*id).to_owned()),
            });
        }
        [id, "--guide"] if !id.starts_with("--") => {
            return Err(format!(
                "Name the chat app first: /im <platform> --guide {id}"
            ));
        }
        _ => return Err(usage.to_owned()),
    }
    Ok(ImArguments {
        platform: None,
        guide: None,
    })
}

fn platform_keys() -> String {
    PLATFORMS
        .iter()
        .map(|platform| platform.key)
        .collect::<Vec<_>>()
        .join(", ")
}

fn open(
    app: &mut App,
    config_path: PathBuf,
    platform: Option<&'static Platform>,
    guide_plugin: Option<String>,
) {
    let existing = setup::inspect(&config_path);
    let selected = platform
        .and_then(|platform| PLATFORMS.iter().position(|p| std::ptr::eq(p, platform)))
        .unwrap_or(0);
    let mut ui = ImSetupUi {
        controller: None,
        config_path,
        existing,
        platform: None,
        step: Step::Platform { selected },
        form: Vec::new(),
        focus: 0,
        form_error: None,
        verified: None,
        pairing: None,
        re_pair: false,
        owners: Vec::new(),
        storage: SecretStorage::ConfigFile,
        saved: None,
        channels: ChannelStatus::new(),
        pending: None,
        last_refresh: None,
        control_error: None,
        status_error: None,
        copy_request: None,
        guide: GuideState::default(),
        opened: Instant::now(),
    };
    if let Some(platform) = platform {
        ui.choose(platform);
    }
    if let (Some(plugin), Some(platform)) = (guide_plugin, ui.platform) {
        // Fetch once, now, for the platform this panel opened on: never per render or key.
        let user_config_dir =
            super::tui_plugins::user_config_dir(app).map(std::path::Path::to_path_buf);
        ui.start_guide(user_config_dir, plugin, platform.key);
        ui.step = Step::Guide { from_form: false };
    }
    app.status = ui.status_hint().to_owned();
    app.im_setup = Some(ui);
    app.cancel_prompt_autocomplete();
    app.scroll_from_bottom = 0;
}

/// The result of loading a package's setup guide for one platform.
enum GuideResult {
    Ready(ImSetupGuide),
    Unavailable(String),
}

/// The optional package setup guide shown on the "Create bot" step.
#[derive(Default)]
struct GuideState {
    /// The package `/im --guide` named, kept so a later platform can be fetched too.
    plugin: Option<String>,
    /// The user configuration directory the load reads, taken once when the panel opens.
    user_config_dir: Option<PathBuf>,
    /// The platform key the guide was requested for, so a later change of
    /// platform never shows another platform's text.
    platform: Option<&'static str>,
    loading: Option<oneshot::Receiver<GuideResult>>,
    guide: Option<ImSetupGuide>,
    /// Why the opted-in guide is not shown; the native instructions stay.
    note: Option<String>,
}

impl GuideState {
    fn is_loading(&self) -> bool {
        self.loading.is_some()
    }

    /// The guide text for the platform currently shown, exactly as authenticated.
    fn for_platform(&self, platform: &str) -> Option<&ImSetupGuide> {
        self.guide
            .as_ref()
            .filter(|_| self.platform == Some(platform))
    }

    /// A short, platform-scoped line about the guide for the platform currently
    /// shown, or `None` when a guide is shown. It is painted in the panel, so the
    /// explanation is visible without the shared feedback control.
    fn status_banner(&self, platform: &str) -> Option<GuideBanner<'_>> {
        if self.is_loading() {
            return Some(GuideBanner::Loading);
        }
        self.note
            .as_deref()
            .filter(|_| self.platform.is_some_and(|shown| shown == platform))
            .map(GuideBanner::Unavailable)
    }
}

/// The guide banner state painted above the "Create bot" steps.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum GuideBanner<'a> {
    Loading,
    Unavailable(&'a str),
}

impl ImSetupUi {
    /// Remember the opted-in package and show its guide for `platform`.
    ///
    /// Only the verified package manifest is read; no plugin runtime, credential, or
    /// native adapter is involved. The result arrives through [`poll`].
    fn start_guide(
        &mut self,
        user_config_dir: Option<PathBuf>,
        plugin: String,
        platform: &'static str,
    ) {
        self.guide = GuideState {
            plugin: Some(plugin),
            user_config_dir,
            ..GuideState::default()
        };
        self.load_guide(platform);
    }

    /// Start the opted-in guide read for `platform`, replacing any earlier one.
    fn load_guide(&mut self, platform: &'static str) {
        let Some(plugin) = self.guide.plugin.clone() else {
            return;
        };
        self.guide.platform = Some(platform);
        self.guide.loading = None;
        self.guide.guide = None;
        self.guide.note = None;
        let Some(user_config_dir) = self.guide.user_config_dir.clone() else {
            // The reason has to survive one dock row: name the cause, not the fix.
            self.guide.note = Some("Plugins are disabled for this profile.".to_owned());
            return;
        };
        let (sender, result) = oneshot::channel();
        // The TUI opens the panel from inside its runtime; a test that opens it without
        // one still gets the file work done and delivered through the same channel.
        let load = move || {
            let outcome = match vanora_core::runtime::plugins::read_installed_im_setup_guide(
                &user_config_dir,
                &plugin,
                platform,
            ) {
                Ok(guide) => GuideResult::Ready(guide),
                Err(error) => GuideResult::Unavailable(format!(
                    "Setup guide from {plugin} for {platform} is unavailable: {error}."
                )),
            };
            let _ = sender.send(outcome);
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn_blocking(load);
            }
            Err(_) => load(),
        }
        self.guide.loading = Some(result);
    }

    fn choose(&mut self, platform: &'static Platform) {
        if self
            .platform
            .is_none_or(|current| !std::ptr::eq(current, platform))
        {
            let saved = self
                .existing
                .channel_for(platform)
                .filter(|_| self.matches_channel(platform))
                .map(|channel| &channel.env);
            self.form = platform
                .fields
                .iter()
                .map(|field| {
                    let from_file = saved
                        .and_then(|env| env.get(field.env))
                        .filter(|value| !value.trim().is_empty());
                    let from_env = std::env::var(field.env)
                        .ok()
                        .filter(|value| !value.trim().is_empty());
                    let (value, source) = match (from_file, from_env) {
                        (Some(value), _) => (value.clone(), Some("im.json")),
                        (None, Some(value)) => (value, Some("environment")),
                        (None, None) => (String::new(), None),
                    };
                    FieldInput {
                        field,
                        input: LineEditor::at_end(value.trim()),
                        source,
                    }
                })
                .collect();
            self.storage = if self.form.iter().any(|input| {
                input.field.kind == FieldKind::Secret && input.source == Some("environment")
            }) {
                SecretStorage::Environment
            } else {
                SecretStorage::ConfigFile
            };
            self.focus = 0;
            self.verified = None;
            self.owners.clear();
        }
        self.platform = Some(platform);
        self.form_error = None;
        self.step = if self.guide.plugin.is_some() {
            Step::Guide { from_form: false }
        } else {
            Step::Credentials
        };
        // The opted-in guide belongs to the platform it was fetched for. Picking
        // another platform drops the old text at once and fetches that platform's
        // entry, while a matching choice keeps an in-flight result.
        if self
            .guide
            .platform
            .is_some_and(|selected| selected != platform.key)
        {
            self.load_guide(platform.key);
        }
    }

    fn platform(&self) -> &'static Platform {
        self.platform.unwrap_or(&PLATFORMS[0])
    }

    fn values(&self) -> BTreeMap<String, String> {
        self.form
            .iter()
            .filter_map(|input| {
                let value = input.input.trim().to_owned();
                (!value.is_empty()).then(|| (input.field.env.to_owned(), value))
            })
            .collect()
    }

    /// Owners the file already lists for this platform's adapter instance.
    fn existing_owners(&self) -> Vec<&str> {
        let prefix = format!("{}:", self.instance());
        self.existing
            .owners
            .iter()
            .filter(|owner| owner.starts_with(&prefix))
            .map(String::as_str)
            .collect()
    }

    fn show_list(&mut self) {
        let selected = PLATFORMS
            .iter()
            .position(|platform| platform.key == self.platform().key)
            .unwrap_or(0);
        self.re_pair = false;
        self.step = Step::Platform { selected };
        self.last_refresh = None;
    }

    fn control(&mut self, action: Control) {
        let Some((control, tool_dir)) = self.controller.clone() else {
            return;
        };
        let (sender, result) = oneshot::channel();
        tokio::spawn(async move {
            let response = control(action != Control::Status, tool_dir)
                .await
                .map_err(|error| sanitize_terminal_text(&format!("{error:#}")));
            let _ = sender.send(response);
        });
        self.pending = Some(PendingControl { action, result });
    }

    fn applying(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|request| request.action != Control::Status)
    }

    fn set_enabled(&mut self, platform: &'static Platform, enabled: bool, action: Control) {
        self.control_error = None;
        self.status_error = None;
        if setup::inspect(&self.config_path) != self.existing {
            self.control_error =
                Some("The configuration changed. Reopen /im to refresh it.".to_owned());
            return;
        }
        if let Err(error) = setup::set_managed_enabled(&self.config_path, platform.adapter, enabled)
        {
            self.control_error = Some(sanitize_terminal_text(&format!("{error:#}")));
            return;
        }
        self.existing = setup::inspect(&self.config_path);
        self.saved = None;
        self.channels.remove(platform.adapter);
        if action == Control::DisconnectForPairing {
            // Re-pair with saved credentials, never a draft left in another form.
            self.platform = None;
            self.choose(platform);
            self.step = Step::Disconnecting;
        }
        self.control(action);
    }

    fn save(&mut self) {
        // The panel can stay open for a long time while the user creates a bot.
        // A channel created elsewhere in the meantime was never approved for replacement.
        if setup::inspect(&self.config_path) != self.existing {
            self.step = Step::Review {
                error: Some("The configuration changed. Reopen /im before saving.".to_owned()),
            };
            return;
        }
        match setup::save_managed(&self.config_path, &self.plan()) {
            Ok(saved) => {
                self.saved = Some(saved);
                self.existing = setup::inspect(&self.config_path);
                self.channels.remove(self.platform().adapter);
                self.show_list();
                self.platform = None;
                self.form.clear();
                self.pairing = None;
                self.verified = None;
                self.owners.clear();
                self.control_error = None;
                self.control(Control::Apply);
            }
            Err(error) => {
                self.step = Step::Review {
                    error: Some(sanitize_terminal_text(&format!("{error:#}"))),
                };
            }
        }
    }

    fn finish_pairing(&mut self) {
        self.stop_pairing();
        if self.existing.channel_for(self.platform()).is_some()
            || !self.existing_owners().is_empty()
        {
            self.step = Step::Review { error: None };
        } else {
            self.save();
        }
    }

    fn start_check(&mut self) {
        let platform = self.platform();
        let values = self.values();
        if let Err((env, message)) = setup::check_values(platform, &values) {
            if let Some(index) = self.form.iter().position(|input| input.field.env == env) {
                self.focus = index;
            }
            self.step = Step::Credentials;
            self.form_error = Some(sanitize_terminal_text(&message));
            return;
        }
        self.form_error = None;
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.form_error = Some("Credential verification needs the running TUI.".to_owned());
            return;
        };
        let (sender, result) = oneshot::channel();
        runtime.spawn(async move {
            let _ = sender.send(setup::verify(platform, &values).await);
        });
        self.step = Step::Checking { result };
    }

    fn start_pairing(&mut self) {
        let platform = self.platform();
        let mut env = self.values();
        if let Some(instance) = self
            .existing
            .channel_for(platform)
            .and_then(|channel| channel.env.get(platform.instance_env))
        {
            env.insert(platform.instance_env.to_owned(), instance.clone());
        }
        for (name, value) in platform.presets {
            env.insert((*name).to_owned(), (*value).to_owned());
        }
        if let Some(verified) = &self.verified {
            env.extend(verified.learned.clone());
        }
        let code = setup::pairing_code();
        let (probe, state) = match Probe::adapter_for_pairing(platform.adapter, env, code.clone()) {
            Ok(probe) => (Some(probe), PairState::Starting),
            Err(error) => (
                None,
                PairState::Stopped(sanitize_terminal_text(&format!("{error:#}"))),
            ),
        };
        let manual = self
            .pairing
            .as_mut()
            .and_then(|pairing| pairing.manual.take());
        self.pairing = Some(Pairing {
            probe,
            code,
            instance: None,
            state,
            log: Vec::new(),
            hint: None,
            manual,
            manual_error: None,
        });
        self.step = Step::Pair;
    }

    fn stop_pairing(&mut self) {
        let Some(pairing) = self.pairing.as_mut() else {
            return;
        };
        // Ctrl+C closes the panel immediately, but a reply already queued after
        // a match still needs its probe until the confirmation attempt ends.
        if let Some(mut probe) = pairing.probe.take()
            && pairing.state == PairState::Confirming
        {
            tokio::spawn(async move {
                while let Some(event) = probe.next().await {
                    if matches!(event, ProbeEvent::Stopped(_)) {
                        break;
                    }
                }
            });
        }
    }

    fn instance(&self) -> String {
        self.pairing
            .as_ref()
            .and_then(|pairing| pairing.instance.clone())
            .or_else(|| {
                self.existing
                    .channel_for(self.platform())?
                    .env
                    .get(self.platform().instance_env)
                    .cloned()
            })
            .unwrap_or_else(|| self.platform().default_instance().to_owned())
    }

    fn add_owner(&mut self, entry: String, name: Option<String>) {
        if self.existing.owners.contains(&entry)
            || self.owners.iter().any(|owner| owner.entry == entry)
        {
            return;
        }
        self.owners.push(PairedOwner { entry, name });
    }

    fn plan(&self) -> SetupPlan {
        SetupPlan {
            platform: self.platform(),
            values: self.values(),
            learned: self
                .verified
                .as_ref()
                .map(|verified| verified.learned.clone())
                .unwrap_or_default(),
            owners: self
                .owners
                .iter()
                .map(|owner| owner.entry.clone())
                .collect(),
            storage: self.storage,
        }
    }

    fn bot_name(&self) -> String {
        self.verified
            .as_ref()
            .map(|verified| sanitize_single_line(&verified.identity))
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "the bot".to_owned())
    }

    /// The text `c` copies on the pairing step: the one-tap link when there is
    /// one, the code otherwise.
    fn pairing_copy_text(&self) -> Option<(String, &'static str)> {
        let pairing = self.pairing.as_ref()?;
        match self
            .verified
            .as_ref()
            .and_then(|verified| verified.telegram_username.as_deref())
        {
            Some(username) => Some((
                setup::telegram_start_url(username, &pairing.code),
                "pairing link",
            )),
            None => Some((pairing.code.clone(), "pairing code")),
        }
    }

    fn status_hint(&self) -> &'static str {
        match &self.step {
            Step::Platform { .. } => "IM · ↑/↓ select · Enter configure · Esc close",
            Step::Guide { .. } => "IM · Enter continue · Esc back",
            Step::Credentials => "IM · ↑/↓ field · Enter verify · F1 help · Esc back",
            Step::Checking { .. } => "IM · checking credentials · Esc back",
            Step::CheckFailed { .. } => "IM · Enter check again · Esc edit credentials",
            Step::Pair => "IM · send the code in a DM · m enter ID · Esc back",
            Step::Review { .. } => "IM · Enter save and connect · Esc back",
            Step::Disconnecting => "IM · disconnecting before pairing",
        }
    }

    fn spinner(&self) -> &'static str {
        let frame = (self.opened.elapsed().as_millis() / 100) as usize % SPINNER.len();
        SPINNER[frame]
    }
}

/// The text a key asked to copy and what it is called, taken once.
pub(super) fn take_copy_request(app: &mut App) -> Option<(String, &'static str)> {
    app.im_setup.as_mut().and_then(|ui| ui.copy_request.take())
}

/// Whether the panel shows something that moves on its own, so the event loop
/// keeps repainting it.
pub(super) fn is_animating(app: &App) -> bool {
    app.im_setup.as_ref().is_some_and(is_animating_ui)
}

/// Drain the check result and the probe. Called once per TUI loop iteration;
/// returns whether anything changed.
pub(super) fn poll(app: &mut App) -> bool {
    let Some(ui) = app.im_setup.as_mut() else {
        return false;
    };
    let mut changed = poll_control(ui);
    if let Step::Checking { result } = &mut ui.step {
        match result.try_recv() {
            Ok(Ok(verified)) => {
                ui.verified = Some(verified);
                if ui.re_pair || ui.existing.channel_for(ui.platform()).is_none() {
                    ui.start_pairing();
                } else {
                    ui.step = Step::Review { error: None };
                }
                changed = true;
            }
            Ok(Err(message)) => {
                ui.step = Step::CheckFailed {
                    message: sanitize_terminal_text(&message),
                };
                changed = true;
            }
            Err(oneshot::error::TryRecvError::Empty) => {}
            Err(oneshot::error::TryRecvError::Closed) => {
                ui.step = Step::CheckFailed {
                    message: "The check stopped unexpectedly.".to_owned(),
                };
                changed = true;
            }
        }
    }
    if matches!(ui.step, Step::Pair) {
        changed |= poll_probe(ui);
    }
    changed |= poll_guide(ui);
    if changed {
        app.status = ui.status_hint().to_owned();
    }
    changed
}

fn poll_control(ui: &mut ImSetupUi) -> bool {
    let Some(request) = &mut ui.pending else {
        if matches!(ui.step, Step::Platform { .. })
            && ui.existing.channels.iter().any(|channel| channel.managed)
            && ui
                .last_refresh
                .is_none_or(|last| last.elapsed() >= STATUS_INTERVAL)
        {
            ui.control(Control::Status);
        }
        return false;
    };
    let action = request.action;
    let response = match request.result.try_recv() {
        Ok(response) => response,
        Err(oneshot::error::TryRecvError::Empty) => return false,
        Err(oneshot::error::TryRecvError::Closed) => {
            Err("The connection request stopped unexpectedly.".to_owned())
        }
    };
    ui.pending = None;
    ui.last_refresh = Some(Instant::now());
    match response {
        Ok(channels) => {
            ui.channels = channels
                .into_iter()
                .map(|(name, status)| (name, sanitize_single_line(&status)))
                .collect();
            ui.status_error = None;
            if action == Control::DisconnectForPairing {
                if ui.channels.contains_key(ui.platform().adapter) {
                    ui.show_list();
                    ui.control_error = Some(
                        "The account is still running. Disconnect it before pairing.".to_owned(),
                    );
                } else {
                    ui.re_pair = true;
                    ui.start_check();
                }
            }
        }
        Err(message) => {
            ui.channels.clear();
            if action == Control::Status {
                ui.status_error = Some(message);
            } else {
                if action == Control::DisconnectForPairing {
                    ui.show_list();
                }
                ui.control_error =
                    Some(format!("Saved, but could not sync connections: {message}"));
            }
        }
    }
    true
}

/// Collect the opted-in package setup guide. Called once per TUI loop iteration; returns
/// whether anything changed.
fn poll_guide(ui: &mut ImSetupUi) -> bool {
    let Some(result) = ui.guide.loading.as_mut() else {
        return false;
    };
    match result.try_recv() {
        Ok(GuideResult::Ready(guide)) => {
            ui.guide.loading = None;
            ui.guide.guide = Some(guide);
            ui.guide.note = None;
            true
        }
        Ok(GuideResult::Unavailable(note)) => {
            ui.guide.loading = None;
            ui.guide.guide = None;
            ui.guide.note = Some(sanitize_terminal_text(&note));
            true
        }
        Err(oneshot::error::TryRecvError::Empty) => false,
        Err(oneshot::error::TryRecvError::Closed) => {
            let platform = ui.guide.platform.unwrap_or_default();
            ui.guide.loading = None;
            ui.guide.note = Some(format!(
                "The package setup guide for {platform} could not be read."
            ));
            true
        }
    }
}

fn poll_probe(ui: &mut ImSetupUi) -> bool {
    let mut events = Vec::new();
    if let Some(probe) = ui
        .pairing
        .as_mut()
        .and_then(|pairing| pairing.probe.as_mut())
    {
        while let Some(event) = probe.try_next() {
            events.push(event);
        }
    }
    let changed = !events.is_empty();
    for event in events {
        apply_probe_event(ui, event);
    }
    changed
}

fn apply_probe_event(ui: &mut ImSetupUi, event: ProbeEvent) {
    let adapter = ui.platform().name;
    match event {
        ProbeEvent::Ready { instance, .. } => {
            if let Some(pairing) = ui.pairing.as_mut() {
                pairing.instance = Some(instance);
                if pairing.state == PairState::Starting {
                    pairing.state = PairState::Waiting;
                }
            }
        }
        ProbeEvent::Message(message) => {
            // The gated probe emits only the first matching private message.
            // Keep it alive while it sends the reply and releases the bot connection.
            let entry = setup::owner_entry(&ui.instance(), &message.sender.id);
            let name = message
                .sender
                .name
                .as_deref()
                .map(sanitize_single_line)
                .filter(|name| !name.is_empty());
            ui.add_owner(entry, name);
            if let Some(pairing) = ui.pairing.as_mut() {
                pairing.manual = None;
                pairing.manual_error = None;
                pairing.state = PairState::Confirming;
                if let Some(probe) = &pairing.probe {
                    probe.post(
                        message.chat,
                        "✅ Pairing code accepted. Check the connection in the terminal.",
                    );
                }
            }
        }
        ProbeEvent::Notice(notice) => {
            let level = match notice.level {
                vanora_core::im::channel::NoticeLevel::Info => "info",
                vanora_core::im::channel::NoticeLevel::Warn => "warning",
                vanora_core::im::channel::NoticeLevel::Error => "error",
            };
            push_log(ui, format!("{level}: {}", notice.message));
        }
        ProbeEvent::Log(line) => push_log(ui, line),
        ProbeEvent::Stopped(error) => {
            if let Some(pairing) = ui.pairing.as_mut() {
                pairing.probe = None;
                if pairing.state == PairState::Confirming {
                    ui.finish_pairing();
                } else {
                    pairing.state = PairState::Stopped(sanitize_terminal_text(
                        &error.unwrap_or_else(|| format!("The {adapter} adapter stopped.")),
                    ));
                }
            }
        }
    }
}

fn push_log(ui: &mut ImSetupUi, line: String) {
    let Some(pairing) = ui.pairing.as_mut() else {
        return;
    };
    let lowered = line.to_ascii_lowercase();
    if lowered.contains("conflict") || lowered.contains("409") {
        pairing.hint =
            Some("Another program is reading this bot's messages. Disconnect it while pairing.");
    } else if lowered.contains("address")
        && (lowered.contains("in use") || lowered.contains("bind"))
    {
        pairing.hint = Some(
            "The listen address is taken, perhaps by a running bridge. Stop it, or pick another \
             listen address.",
        );
    } else if lowered.contains("4014") || lowered.contains("intent") {
        pairing.hint =
            Some("Turn on Message Content Intent under Bot › Privileged Gateway Intents.");
    }
    pairing.log.push(sanitize_single_line(&line));
    if pairing.log.len() > MAX_LOG_LINES {
        pairing.log.remove(0);
    }
}

/// Whether the open `/im` panel currently focuses a text field that accepts pasted text.
pub(super) fn accepts_paste(app: &App) -> bool {
    paste_focus(app).is_some()
}

pub(super) fn paste_focus(app: &App) -> Option<usize> {
    let ui = app.im_setup.as_ref()?;
    match &ui.step {
        Step::Credentials => ui.form.get(ui.focus).map(|_| ui.focus),
        Step::Pair => ui.pairing.as_ref()?.manual.as_ref().map(|_| usize::MAX),
        _ => None,
    }
}

pub(super) fn diagnostics(app: &App) -> impl Iterator<Item = &str> {
    app.im_setup.iter().flat_map(|ui| {
        let mut notes = None;
        let messages = match &ui.step {
            Step::Platform { selected } => [
                ui.existing.problem.as_deref(),
                ui.control_error.as_deref(),
                ui.channel_error(*selected),
            ],
            Step::Credentials => [ui.form_error.as_deref(), None, None],
            Step::CheckFailed { message } => [Some(message.as_str()), None, None],
            Step::Review { error } => [error.as_deref(), None, None],
            Step::Pair => {
                notes = ui
                    .verified
                    .as_ref()
                    .map(|verified| verified.notes.as_slice());
                ui.pairing.as_ref().map_or([None; 3], |pairing| {
                    [
                        match &pairing.state {
                            PairState::Stopped(message) => Some(message.as_str()),
                            _ => None,
                        },
                        pairing.hint,
                        pairing.manual_error.as_deref(),
                    ]
                })
            }
            _ => [None; 3],
        };
        notes
            .into_iter()
            .flatten()
            .map(String::as_str)
            .chain(messages.into_iter().flatten())
    })
}

/// Close `/im` cleanly, stopping any running pairing probe without clearing the prompt draft.
pub(super) fn cancel(app: &mut App) -> bool {
    let Some(mut ui) = app.im_setup.take() else {
        return false;
    };
    ui.stop_pairing();
    app.status = "IM setup closed".to_owned();
    true
}

/// Route a bracketed paste into the focused text field.
pub(super) fn handle_paste(app: &mut App, text: &str) -> bool {
    let Some(ui) = app.im_setup.as_mut() else {
        return false;
    };
    let pasted = normalize_bracketed_paste(text);
    let pasted: String = pasted
        .trim()
        .chars()
        .filter(|ch| !ch.is_control())
        .collect();
    if pasted.is_empty() {
        return false;
    }
    let insert = |input: &mut LineEditor| {
        input.insert(&pasted);
        true
    };
    match &ui.step {
        Step::Credentials => edit_credentials(ui, insert),
        Step::Pair => ui
            .pairing
            .as_mut()
            .is_some_and(|pairing| edit_manual_owner(pairing, insert)),
        _ => false,
    }
}

fn edit_credentials(ui: &mut ImSetupUi, edit: impl FnOnce(&mut LineEditor) -> bool) -> bool {
    let Some(input) = ui.form.get_mut(ui.focus) else {
        return false;
    };
    if !edit(&mut input.input) {
        return false;
    }
    input.source = None;
    ui.form_error = None;
    ui.verified = None;
    ui.owners.clear();
    true
}

fn edit_manual_owner(pairing: &mut Pairing, edit: impl FnOnce(&mut LineEditor) -> bool) -> bool {
    if pairing.manual.as_mut().is_some_and(edit) {
        pairing.manual_error = None;
        return true;
    }
    false
}

pub(super) fn handle_key(app: &mut App, key: KeyEvent) -> bool {
    // Ctrl+C belongs to the app: the panel must not make the exit gesture unreachable.
    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        return false;
    }
    if app.im_setup.is_some()
        && app
            .keymap
            .current()
            .matches(&key, crate::keymap::CLIPBOARD_PASTE_IMAGE)
    {
        return false;
    }
    let Some(mut ui) = app.im_setup.take() else {
        return false;
    };
    if handle_step_key(&mut ui, &key, &mut app.status) {
        app.status = ui.status_hint().to_owned();
        app.im_setup = Some(ui);
    }
    true
}

/// Handle one key; returns false when the panel closes. `status` receives the
/// closing message.
fn handle_step_key(ui: &mut ImSetupUi, key: &KeyEvent, status: &mut String) -> bool {
    if ui.applying() {
        return true;
    }
    match &mut ui.step {
        Step::Platform { selected } => {
            let platform = &PLATFORMS[*selected];
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => *selected = selected.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => {
                    *selected = (*selected + 1).min(PLATFORMS.len() - 1);
                }
                KeyCode::Home => *selected = 0,
                KeyCode::End => *selected = PLATFORMS.len() - 1,
                KeyCode::Char(digit @ '1'..='9') => {
                    if let Some(platform) = PLATFORMS.get(digit as usize - '1' as usize) {
                        ui.choose(platform);
                    }
                }
                KeyCode::Enter | KeyCode::Right => ui.choose(platform),
                KeyCode::Char('d' | 'r' | 'p') if ui.managed(platform) => {
                    let action = if key.code == KeyCode::Char('p') {
                        Control::DisconnectForPairing
                    } else {
                        Control::Apply
                    };
                    ui.set_enabled(platform, key.code == KeyCode::Char('r'), action);
                }
                KeyCode::Esc | KeyCode::Char('q') => {
                    *status = "IM setup closed".to_owned();
                    return false;
                }
                _ => {}
            }
        }
        Step::Guide { from_form } => match key.code {
            KeyCode::Enter | KeyCode::Right => ui.step = Step::Credentials,
            KeyCode::Esc | KeyCode::Left | KeyCode::Backspace => {
                if *from_form {
                    ui.step = Step::Credentials;
                } else {
                    ui.show_list();
                }
            }
            _ => {}
        },
        Step::Credentials => handle_credentials_key(ui, key),
        Step::Checking { .. } => {
            if key.code == KeyCode::Esc {
                ui.step = Step::Credentials;
            }
        }
        Step::CheckFailed { .. } => match key.code {
            KeyCode::Enter | KeyCode::Char('r') => ui.start_check(),
            KeyCode::Esc | KeyCode::Char('e') | KeyCode::Left => ui.step = Step::Credentials,
            _ => {}
        },
        Step::Pair => handle_pair_key(ui, key),
        Step::Review { .. } => match key.code {
            KeyCode::Enter => ui.save(),
            KeyCode::Esc | KeyCode::Left => {
                ui.pairing = None;
                ui.owners.clear();
                ui.step = Step::Credentials;
            }
            _ => {}
        },
        Step::Disconnecting => {}
    }
    true
}

fn handle_credentials_key(ui: &mut ImSetupUi, key: &KeyEvent) {
    let last = ui.form.len().saturating_sub(1);
    match key.code {
        KeyCode::Up | KeyCode::BackTab => {
            ui.focus = ui.focus.saturating_sub(1);
            ui.form_error = None;
        }
        KeyCode::Down | KeyCode::Tab => {
            ui.focus = (ui.focus + 1).min(last);
            ui.form_error = None;
        }
        KeyCode::Esc => {
            ui.form_error = None;
            ui.show_list();
        }
        KeyCode::F(1) => ui.step = Step::Guide { from_form: true },
        KeyCode::F(2) => {
            ui.storage = match ui.storage {
                SecretStorage::ConfigFile => SecretStorage::Environment,
                SecretStorage::Environment => SecretStorage::ConfigFile,
            };
        }
        KeyCode::Enter => {
            let platform = ui.platform();
            if ui.existing.problem.is_some() {
                ui.form_error = Some("Fix the IM configuration before connecting.".to_owned());
            } else if ui.existing.channel_for(platform).is_some() && !ui.matches_channel(platform) {
                ui.form_error = Some(format!(
                    "The {} channel belongs to another configuration. It will not be overwritten.",
                    platform.adapter
                ));
            } else if !ui.re_pair
                && ui.existing.channel_for(platform).is_some()
                && ui.existing_owners().is_empty()
            {
                ui.form_error = Some(
                    if ui.managed(platform) {
                        "Return to the list and press p to disconnect and pair this account."
                    } else {
                        "This unmanaged account has no owner. Check its owner settings in im.json."
                    }
                    .to_owned(),
                );
            } else {
                ui.start_check();
            }
        }
        _ => {
            edit_credentials(ui, |input| edit_field_key(input, key));
        }
    }
}

fn handle_pair_key(ui: &mut ImSetupUi, key: &KeyEvent) {
    let instance = ui.instance();
    let Some(pairing) = ui.pairing.as_mut() else {
        ui.start_pairing();
        return;
    };
    if pairing.state == PairState::Confirming {
        return;
    }
    if let Some(manual) = pairing.manual.as_mut() {
        match key.code {
            KeyCode::Esc => {
                pairing.manual = None;
                pairing.manual_error = None;
            }
            KeyCode::Enter => {
                let id = manual.trim().to_owned();
                if id.is_empty() || id.chars().any(char::is_whitespace) || id.contains(':') {
                    pairing.manual_error =
                        Some("Enter the ID alone, without spaces or a prefix.".to_owned());
                    return;
                }
                pairing.manual = None;
                pairing.manual_error = None;
                ui.add_owner(setup::owner_entry(&instance, &id), None);
                ui.finish_pairing();
            }
            _ => {
                edit_manual_owner(pairing, |input| edit_field_key(input, key));
            }
        }
        return;
    }
    match key.code {
        KeyCode::Char('m') => {
            pairing.manual = Some(LineEditor::default());
            pairing.manual_error = None;
        }
        KeyCode::Char('r') if matches!(pairing.state, PairState::Stopped(_)) => ui.start_pairing(),
        KeyCode::Char('c') => ui.copy_request = ui.pairing_copy_text(),
        KeyCode::Esc | KeyCode::Left => {
            ui.pairing = None;
            ui.step = Step::Credentials;
        }
        _ => {}
    }
}

/// `/im` argument suggestions: the platform keys.
pub(super) fn argument_suggestions(prefix: &str) -> Vec<PromptAutocompleteItem> {
    let items = PLATFORMS.iter().map(|platform| PromptAutocompleteItem {
        value: platform.key.to_owned(),
        label: platform.key.to_owned(),
        description: platform.name.to_owned(),
        ..Default::default()
    });
    super::rank_prompt_autocomplete_items(prefix, items)
}

impl ImSetupUi {
    fn managed(&self, platform: &Platform) -> bool {
        self.matches_channel(platform)
            && self
                .existing
                .channel_for(platform)
                .is_some_and(|channel| channel.managed)
    }

    fn matches_channel(&self, platform: &Platform) -> bool {
        self.existing.channel_for(platform).is_some_and(|channel| {
            if channel.adapter.as_deref() != Some(platform.adapter) {
                return false;
            }
            // Feishu and Lark share a channel name but use different API hosts.
            if platform.adapter == "feishu" {
                let lark = channel.env.get("FEISHU_API_BASE").is_some_and(|base| {
                    base.trim_end_matches('/')
                        .eq_ignore_ascii_case("https://open.larksuite.com")
                });
                return lark == (platform.key == "lark");
            }
            true
        })
    }

    fn channel_error(&self, selected: usize) -> Option<&str> {
        let platform = &PLATFORMS[selected];
        self.status_error.as_deref().or_else(|| {
            self.channels
                .get(platform.adapter)
                .filter(|status| self.managed(platform) && status.starts_with("Error"))
                .map(String::as_str)
        })
    }
}

fn is_animating_ui(ui: &ImSetupUi) -> bool {
    ui.pending.is_some()
        || matches!(ui.step, Step::Checking { .. })
        || ui.guide.is_loading()
        || (matches!(ui.step, Step::Pair)
            && ui
                .pairing
                .as_ref()
                .is_some_and(|pairing| !matches!(pairing.state, PairState::Stopped(_))))
}

/// The panel rows, framed like the login panel: a blank row first and last.
pub(super) fn render_panel(app: &App, width: u16, max_rows: usize) -> Option<Rows> {
    let ui = app.im_setup.as_ref()?;
    let width = usize::from(width.max(20));
    let mut rows = Rows::new(width);
    rows.blank();
    let title = match ui.platform {
        Some(platform) if !matches!(ui.step, Step::Platform { .. }) => {
            format!("── Connect {} to Vanora ──", platform.name)
        }
        _ => "── Chat connections ──".to_owned(),
    };
    rows.styled(theme::fg("accent"), &title);
    let title_end = rows.lines.len();
    rows.blank();
    match &ui.step {
        Step::Platform { selected } => {
            if max_rows < rows.lines.len() + PLATFORMS.len() {
                rows.lines.truncate(title_end);
            }
            let visible = max_rows.saturating_sub(rows.lines.len()).max(1);
            render_platforms(ui, *selected, visible, &mut rows);
        }
        Step::Guide { .. } => render_guide(ui, max_rows, &mut rows),
        Step::Credentials => render_credentials(ui, &mut rows),
        Step::Checking { .. } => {
            rows.text(&format!(
                "{} Checking the credentials with {}…",
                ui.spinner(),
                ui.platform().name
            ));
        }
        Step::CheckFailed { message } => {
            rows.diagnostic(theme::fg("error"), "✗ ", message);
            rows.blank();
            rows.hint("Enter check again · e edit credentials · Esc back");
        }
        Step::Pair => render_pair(ui, &mut rows),
        Step::Review { error } => render_review(ui, error.as_deref(), &mut rows),
        Step::Disconnecting => rows.text(&format!(
            "{} Disconnecting {} before pairing…",
            ui.spinner(),
            ui.platform().name
        )),
    }
    if let Some(range) = &mut rows.feedback_rows {
        // Reserve one row for the shared shortcut without clipping the text sent to the clipboard.
        if range.end >= max_rows && range.start + 1 < max_rows {
            rows.lines.drain(max_rows - 1..range.end);
            range.end = max_rows - 1;
        }
        let hint = crate::feedback::inline_selection_hint(app);
        let line = text::line(vec![text::span(theme::fg("dim"), format!("  {hint}"))]);
        if let Some(blank) = rows
            .lines
            .get_mut(range.end)
            .filter(|line| line.spans.is_empty())
        {
            *blank = line;
        } else {
            rows.lines.insert(range.end, line);
        }
    }
    rows.blank();
    Some(rows)
}

fn render_platforms(ui: &ImSetupUi, selected: usize, visible: usize, rows: &mut Rows) {
    let start = selected
        .saturating_sub(visible / 2)
        .min(PLATFORMS.len().saturating_sub(visible));
    for (index, platform) in PLATFORMS.iter().enumerate().skip(start).take(visible) {
        let status = match ui.existing.channel_for(platform) {
            None => platform.summary,
            Some(_) if !ui.matches_channel(platform) => "Configured elsewhere",
            Some(channel) if !channel.managed => "Configured · unmanaged",
            Some(channel) => match ui.channels.get(&channel.name) {
                Some(message) if message.starts_with("Error") => "Error",
                Some(status) => status.as_str(),
                None if !channel.enabled => "Disconnected",
                None if ui.applying() => "Connecting…",
                None => "Offline",
            },
        };
        rows.select(
            &format!(
                "{} {:<9}  {}",
                index + 1,
                platform.name,
                sanitize_single_line(status)
            ),
            index == selected,
        );
    }
    rows.blank();
    if ui.applying() {
        rows.text(&format!("{} Updating connections…", ui.spinner()));
    } else if ui.managed(&PLATFORMS[selected]) {
        rows.hint(
            "Enter configure · d disconnect · r reconnect · p disconnect and re-pair · Esc close",
        );
    } else {
        rows.hint("↑/↓ select · Enter configure · Esc close");
    }
    if let Some(problem) = &ui.existing.problem {
        rows.diagnostic(
            theme::fg("warning"),
            "⚠ ",
            &format!(
                "{}: {problem}. Fix or move the file before saving.",
                display_path(&ui.existing.path)
            ),
        );
    }
    for message in [ui.control_error.as_deref(), ui.channel_error(selected)]
        .into_iter()
        .flatten()
    {
        rows.diagnostic(theme::fg("error"), "✗ ", message);
    }
    if let Some(saved) = &ui.saved {
        rows.styled(
            theme::fg("success"),
            &format!("✓ Saved {}", display_path(&saved.path)),
        );
        if let Some(backup) = &saved.backup {
            rows.muted(&format!("  Previous version: {}", display_path(backup)));
        }
    }
}

/// Keep the native instructions and controls intact. The package note can use
/// only the rows left after those instructions and the panel's final blank row.
fn render_guide(ui: &ImSetupUi, max_rows: usize, rows: &mut Rows) {
    let platform = ui.platform();
    rows.text(&format!(
        "Create a {} bot and gather its credentials:",
        platform.name
    ));
    rows.blank();
    for (index, step) in platform.steps.iter().enumerate() {
        rows.numbered(index + 1, step);
    }
    if let Some(callback) = &platform.callback {
        let listen = platform
            .field(callback.listen_env)
            .and_then(|field| field.default)
            .unwrap_or("127.0.0.1");
        rows.blank();
        rows.wrapped(
            theme::fg("muted"),
            "ⓘ ",
            &format!(
                "{} pushes messages to your server: expose https://<your public host>{} \
                 (through a reverse proxy or a tunnel) and forward it to {listen}.",
                platform.name, callback.path
            ),
        );
    }
    rows.blank();
    rows.hint("Enter I have the credentials · Esc back");

    let room = max_rows.saturating_sub(rows.lines.len() + 1);
    if room == 0 {
        return;
    }
    if let Some(guide) = ui.guide.for_platform(platform.key) {
        let note = format!("Setup guide from package {}: {}", guide.plugin, guide.text);
        rows.clipped_note(theme::fg("muted"), &note, room);
    } else if let Some(banner) = ui.guide.status_banner(platform.key) {
        let note = match banner {
            GuideBanner::Loading => "Looking for the package setup guide…".to_owned(),
            GuideBanner::Unavailable(reason) => format!("No package guide. {reason}"),
        };
        rows.clipped_note(theme::fg("warning"), &note, 1);
    }
}

fn render_credentials(ui: &ImSetupUi, rows: &mut Rows) {
    let platform = ui.platform();
    rows.text(&format!("Enter the {} credentials:", platform.name));
    rows.blank();
    let label_width = ui
        .form
        .iter()
        .map(|input| display_width(input.field.label) + usize::from(input.field.required) * 2)
        .max()
        .unwrap_or(0);
    for (index, input) in ui.form.iter().enumerate() {
        let focused = index == ui.focus;
        let field = input.field;
        let mut label = field.label.to_owned();
        if field.required {
            label.push_str(" *");
        }
        let label = format!(
            "{}{label}{}  ",
            if focused { "› " } else { "  " },
            " ".repeat(label_width.saturating_sub(display_width(&label)))
        );
        let value_width = rows.width.saturating_sub(display_width(&label) + 1).max(8);
        let value = input.input.as_str();
        let mut spans = vec![text::span(
            if focused {
                theme::fg("accent")
            } else {
                theme::fg("muted")
            },
            label,
        )];
        if value.is_empty() {
            let placeholder = match field.default {
                Some(default) => format!("{default} (default)"),
                None if field.required => "required".to_owned(),
                None => "optional".to_owned(),
            };
            if focused {
                spans.push(text::span(theme::fg("text"), "█"));
            }
            spans.push(text::span(theme::fg("dim"), placeholder));
        } else if field.kind == FieldKind::Secret {
            let count = value.chars().count();
            let mut shown = "•".repeat(count.min(24));
            if focused {
                shown.push('█');
            }
            spans.push(text::span(theme::fg("text"), shown));
            spans.push(text::span(theme::fg("dim"), format!(" {count} characters")));
        } else {
            spans.push(text::span(
                theme::fg("text"),
                visible_input(&input.input, focused, value_width),
            ));
        }
        if let Some(source) = input.source {
            spans.push(text::span(theme::fg("dim"), format!(" · from {source}")));
        }
        rows.line(text::line(spans));
    }
    rows.blank();
    if let Some(input) = ui.form.get(ui.focus) {
        rows.wrapped(theme::fg("dim"), "  ", input.field.help);
    }
    if let Some(error) = &ui.form_error {
        rows.diagnostic(theme::fg("error"), "✗ ", error);
    }
    rows.blank();
    match ui.storage {
        SecretStorage::ConfigFile => rows.muted("Secrets: im.json · F2 use environment variables"),
        SecretStorage::Environment => {
            rows.muted("Secrets: environment · F2 save in im.json");
            let secrets = ui.plan().environment_secrets();
            if !secrets.is_empty() {
                rows.muted(&format!(
                    "The connection needs {} in its environment.",
                    secrets.join(", ")
                ));
            }
        }
    }
    rows.hint("Type or paste · ↑/↓ field · Enter verify · F1 guide · Esc back");
}

/// The text of a focused plain field with a block cursor, scrolled so the
/// cursor stays visible.
fn visible_input(input: &LineEditor, focused: bool, width: usize) -> String {
    let sanitized = sanitize_single_line(input);
    let mut chars = sanitized.graphemes(true).collect::<Vec<_>>();
    let cursor = if focused {
        input.cursor.min(chars.len())
    } else {
        chars.len()
    };
    if focused {
        chars.insert(cursor, "█");
    }
    let mut start = 0;
    let total = |from: usize, to: usize| {
        chars[from..to]
            .iter()
            .map(|ch| display_width(ch))
            .sum::<usize>()
    };
    while start < cursor && total(start, (cursor + 1).min(chars.len())) > width.saturating_sub(1) {
        start += 1;
    }
    let mut shown = if start > 0 {
        "…".to_owned()
    } else {
        String::new()
    };
    for ch in &chars[start..] {
        if display_width(&shown) + display_width(ch) > width {
            break;
        }
        shown.push_str(ch);
    }
    shown
}

fn render_pair(ui: &ImSetupUi, rows: &mut Rows) {
    let platform = ui.platform();
    let bot = ui.bot_name();
    rows.styled(theme::fg("success"), &format!("✓ Verified {bot}"));
    if let Some(verified) = &ui.verified {
        for note in &verified.notes {
            rows.diagnostic(theme::fg("warning"), "  ⚠ ", note);
        }
    }
    let Some(pairing) = &ui.pairing else {
        return;
    };
    // Keep the messages copied together in one selectable block, separate from the pairing code.
    if let PairState::Stopped(message) = &pairing.state {
        rows.diagnostic(
            theme::fg("error"),
            "✗ ",
            &format!("The adapter stopped: {message}"),
        );
    }
    if let Some(hint) = pairing.hint {
        rows.diagnostic(theme::fg("warning"), "  ⚠ ", hint);
    }
    if let Some(error) = &pairing.manual_error {
        rows.diagnostic(theme::fg("error"), "✗ ", error);
    }
    rows.blank();
    if pairing.state == PairState::Confirming {
        rows.text(&format!("{} Confirming your message…", ui.spinner()));
        return;
    }
    rows.text(&format!(
        "Send this one-time code to {bot} in a direct message:"
    ));
    rows.line(text::line(vec![
        text::span(theme::fg("text"), "    "),
        text::span(
            theme::fg("accent").add_modifier(Modifier::BOLD),
            sanitize_terminal_text(&pairing.code),
        ),
    ]));
    if let Some(username) = ui
        .verified
        .as_ref()
        .and_then(|verified| verified.telegram_username.as_deref())
    {
        rows.wrapped(
            theme::fg("muted"),
            "  ",
            &format!(
                "or open {} and tap Start.",
                sanitize_terminal_text(&setup::telegram_start_url(username, &pairing.code))
            ),
        );
    }
    if let Some(invite) = ui
        .verified
        .as_ref()
        .and_then(|verified| verified.discord_invite.as_deref())
    {
        rows.wrapped(
            theme::fg("muted"),
            "  ",
            &format!(
                "DM the bot. It must share a server with you, so \
                 invite it with {}",
                sanitize_terminal_text(invite)
            ),
        );
    }
    if let Some(callback) = &platform.callback {
        let listen = sanitize_terminal_text(
            &ui.values()
                .get(callback.listen_env)
                .cloned()
                .or_else(|| {
                    platform
                        .field(callback.listen_env)
                        .and_then(|field| field.default)
                        .map(str::to_owned)
                })
                .unwrap_or_default(),
        );
        rows.wrapped(
            theme::fg("muted"),
            "  ",
            &format!(
                "Messages arrive through https://<your public host>{} → {listen}. The adapter is \
                 listening now, so this is also the moment to save the callback URL in the {} \
                 console.",
                callback.path, platform.name
            ),
        );
    }
    rows.blank();
    match &pairing.state {
        PairState::Starting => rows.text(&format!(
            "{} Starting the {} adapter…",
            ui.spinner(),
            platform.name
        )),
        PairState::Waiting => rows.text(&format!("{} Waiting for your message…", ui.spinner())),
        PairState::Confirming | PairState::Stopped(_) => {}
    }
    let existing_owners = ui.existing_owners();
    if !existing_owners.is_empty() {
        rows.muted(&format!(
            "  Already owners in the config: {}",
            sanitize_single_line(&existing_owners.join(", "))
        ));
    }
    if !pairing.log.is_empty() {
        for line in &pairing.log {
            rows.line(text::line(vec![text::span(
                theme::fg("dim"),
                text::clip_text(&format!("  │ {}", sanitize_terminal_text(line)), rows.width),
            )]));
        }
    }
    if let Some(manual) = &pairing.manual {
        rows.blank();
        rows.text("Type your sender ID:");
        rows.line(text::line(vec![
            text::span(theme::fg("accent"), "› "),
            text::span(
                theme::fg("text"),
                visible_input(manual, true, rows.width.saturating_sub(4)),
            ),
        ]));
        rows.wrapped(theme::fg("dim"), "  ", platform.sender_id_help);
    }
    rows.blank();
    if pairing.manual.is_some() {
        rows.hint("Enter add owner · Esc cancel");
    } else {
        let mut hints = Vec::new();
        hints.push("m type an ID instead");
        hints.push(
            if ui
                .verified
                .as_ref()
                .is_some_and(|v| v.telegram_username.is_some())
            {
                "c copy link"
            } else {
                "c copy code"
            },
        );
        if matches!(pairing.state, PairState::Stopped(_)) {
            hints.push("r restart");
        }
        hints.push("Esc back");
        rows.hint(&hints.join(" · "));
    }
}

fn render_review(ui: &ImSetupUi, error: Option<&str>, rows: &mut Rows) {
    let platform = ui.platform();
    let plan = ui.plan();
    if ui.existing.channel_for(platform).is_some() {
        rows.text(&format!(
            "Replace the saved {} configuration and let Vanora manage {}?",
            plan.channel_name(),
            ui.bot_name()
        ));
    } else {
        rows.text(&format!("Save and connect {}?", ui.bot_name()));
    }
    rows.blank();
    for owner in &ui.owners {
        let name = owner
            .name
            .as_deref()
            .map(|name| format!(" ({name})"))
            .unwrap_or_default();
        rows.text(&format!("Add owner: {}{name}", owner.entry));
    }
    let existing = ui.existing_owners();
    if !existing.is_empty() {
        rows.text(&format!("Keep existing owners: {}", existing.join(", ")));
    }
    rows.muted(match plan.storage {
        SecretStorage::ConfigFile => "Store credentials in im.json.",
        SecretStorage::Environment => "Read credentials from the environment.",
    });
    if let Some(error) = error {
        rows.blank();
        rows.diagnostic(theme::fg("error"), "✗ ", error);
    }
    rows.blank();
    rows.hint("Enter save and connect · Esc back");
}

/// Rows clipped and wrapped to the panel width.
pub(super) struct Rows {
    pub(super) lines: Vec<Line<'static>>,
    pub(super) feedback_rows: Option<std::ops::Range<usize>>,
    width: usize,
}

impl Rows {
    fn new(width: usize) -> Self {
        Self {
            lines: Vec::new(),
            feedback_rows: None,
            width,
        }
    }

    fn line(&mut self, line: Line<'static>) {
        self.lines.push(line);
    }

    fn blank(&mut self) {
        if self.lines.last().is_none_or(|line| !line.spans.is_empty()) {
            self.lines.push(text::line(Vec::new()));
        }
    }

    fn styled(&mut self, style: ratatui::style::Style, content: &str) {
        self.wrapped(style, "", content);
    }

    fn text(&mut self, content: &str) {
        self.wrapped(theme::fg("text"), "", content);
    }

    fn muted(&mut self, content: &str) {
        self.wrapped(theme::fg("muted"), "", content);
    }

    fn diagnostic(&mut self, style: ratatui::style::Style, prefix: &str, content: &str) {
        let start = self.lines.len();
        self.wrapped(style, prefix, content);
        self.feedback_rows.get_or_insert(start..start).end = self.lines.len();
    }

    fn hint(&mut self, content: &str) {
        self.wrapped(theme::fg("dim"), "  ", content);
    }

    /// `content` word-wrapped, the first row behind `prefix` and the rest
    /// indented under it. Leading spaces of `content` indent every row.
    fn wrapped(&mut self, style: ratatui::style::Style, prefix: &str, content: &str) {
        let sanitized = sanitize_terminal_text(content);
        let body = sanitized.trim_start_matches(' ');
        let prefix = format!("{prefix}{}", &sanitized[..sanitized.len() - body.len()]);
        let content = body;
        let indent = display_width(&prefix);
        let available = self.width.saturating_sub(indent).max(10);
        for (index, row) in wrap_words(content, available).into_iter().enumerate() {
            let lead = if index == 0 {
                prefix.to_owned()
            } else {
                " ".repeat(indent)
            };
            self.lines
                .push(text::line(vec![text::span(style, format!("{lead}{row}"))]));
        }
    }

    /// Ellipsize the optional note rather than letting it displace native guide rows.
    fn clipped_note(&mut self, style: ratatui::style::Style, content: &str, max_lines: usize) {
        let mut rows = wrap_words(&sanitize_terminal_text(content), self.width);
        if rows.len() > max_lines {
            rows.truncate(max_lines);
            if let Some(last) = rows.last_mut() {
                *last = format!("{}…", text::clip_text(last, self.width.saturating_sub(1)));
            }
        }
        for row in rows {
            self.lines.push(text::line(vec![text::span(style, row)]));
        }
    }

    fn numbered(&mut self, number: usize, content: &str) {
        let prefix = format!("  {number}. ");
        let indent = display_width(&prefix);
        let available = self.width.saturating_sub(indent).max(10);
        for (index, row) in wrap_words(content, available).into_iter().enumerate() {
            let lead = if index == 0 {
                text::span(theme::fg("accent"), prefix.clone())
            } else {
                text::span(theme::fg("text"), " ".repeat(indent))
            };
            self.lines
                .push(text::line(vec![lead, text::span(theme::fg("text"), row)]));
        }
    }

    fn select(&mut self, label: &str, selected: bool) {
        let content = text::clip_text(
            &format!("{}{label}", if selected { "→ " } else { "  " }),
            self.width,
        );
        if selected {
            let line = text::line(vec![text::span(
                theme::style(Some("text"), Some("selectedBg")),
                content,
            )]);
            self.lines.push(text::pad(line, self.width as u16));
        } else {
            self.lines
                .push(text::line(vec![text::span(theme::fg("muted"), content)]));
        }
    }
}

/// A path for display, with the home folder shown as `~`.
fn display_path(path: &std::path::Path) -> String {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    let shown = match home.map(PathBuf::from) {
        Some(home) if !home.as_os_str().is_empty() => match path.strip_prefix(&home) {
            Ok(rest) => format!("~{}{}", std::path::MAIN_SEPARATOR, rest.display()),
            Err(_) => path.display().to_string(),
        },
        _ => path.display().to_string(),
    };
    sanitize_single_line(&shown)
}

/// Greedy word wrap by display width; a word longer than a row is split.
fn wrap_words(content: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = Vec::new();
    let mut row = String::new();
    for word in content.split_whitespace() {
        let word_width = display_width(word);
        let row_width = display_width(&row);
        if !row.is_empty() && row_width + 1 + word_width <= width {
            row.push(' ');
            row.push_str(word);
            continue;
        }
        if !row.is_empty() {
            rows.push(std::mem::take(&mut row));
        }
        if word_width <= width {
            row.push_str(word);
            continue;
        }
        for ch in word.chars() {
            let ch = ch.to_string();
            if display_width(&row) + display_width(&ch) > width {
                rows.push(std::mem::take(&mut row));
            }
            row.push_str(&ch);
        }
    }
    if !row.is_empty() || rows.is_empty() {
        rows.push(row);
    }
    rows
}

/// Open the panel on a configuration path of a test's choosing.
#[cfg(test)]
pub(super) fn open_for_test(app: &mut App, config_path: PathBuf) {
    open(app, config_path, None, None);
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyEventKind, KeyEventState};

    use super::*;

    /// The theme is process-wide and set once, so these tests take the same built-in theme as
    /// every other test instead of racing them to it.
    fn init_theme() {
        crate::widgets::init_test_theme();
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    #[test]
    fn a_short_frame_keeps_the_selected_chat_platform_visible() {
        init_theme();
        let temporary = tempfile::tempdir().unwrap();
        let mut app = App::new("test-provider", None, "test-model", String::new(), None);
        open_for_test(&mut app, temporary.path().join("im.json"));
        assert!(handle_key(&mut app, key(KeyCode::End)));

        let backend = ratatui::backend::TestBackend::new(64, 10);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let mut frame = terminal.get_frame();
        crate::draw(&app, &[], 0, &mut frame, crate::ImageProtocol::Off);
        let buffer = frame.buffer_mut();
        let marker = format!("→ {} {}", PLATFORMS.len(), PLATFORMS.last().unwrap().name);
        assert!((0..10).any(|row| {
            (0..64)
                .map(|column| buffer[(column, row)].symbol())
                .collect::<String>()
                .contains(&marker)
        }));
    }

    fn panel_text(app: &App, width: u16) -> String {
        render_panel(app, width, usize::MAX)
            .expect("panel")
            .lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn ui(app: &App) -> &ImSetupUi {
        app.im_setup.as_ref().expect("panel open")
    }

    fn new_app() -> App {
        App::new("test-provider", None, "test-model", String::new(), None)
    }

    fn test_app(directory: &tempfile::TempDir) -> App {
        init_theme();
        let mut app = new_app();
        open_for_test(&mut app, directory.path().join("im.json"));
        app
    }

    /// Install a guide-only package into `directory`, the way `vanora plugin add`
    /// leaves it: package files plus a lockfile entry that pins their digest.
    ///
    /// Installation itself settles both records; this fixture only stages that
    /// state, so the test does not depend on the installer command.
    fn install_guide_package(directory: &tempfile::TempDir, id: &str, manifest: &str) -> PathBuf {
        use vanora_core::runtime::plugins::{
            LockedPluginEntry, PluginsLockFile, write_plugins_lock,
        };
        let root = directory.path().join("plugins").join(id);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("plugin.json"), manifest).unwrap();
        let sha256 = package_digest(manifest);
        let mut lock = PluginsLockFile {
            lock_version: 1,
            plugins: BTreeMap::new(),
        };
        lock.plugins.insert(
            id.to_owned(),
            LockedPluginEntry {
                version: "0.1.0".to_owned(),
                source: "local".to_owned(),
                sha256,
                approved_permissions_hash: "sha256:test".to_owned(),
                enabled: true,
                config: None,
            },
        );
        write_plugins_lock(directory.path(), &lock).unwrap();
        root
    }

    /// The `plugins.lock` digest of a one-file package, computed the way the
    /// installer does: a SHA-256 over the sorted relative paths and their bytes.
    fn package_digest(manifest: &str) -> String {
        use sha2::{Digest as _, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(1u64.to_le_bytes());
        hasher.update(11u64.to_le_bytes());
        hasher.update(b"plugin.json");
        hasher.update((manifest.len() as u64).to_le_bytes());
        hasher.update(manifest.as_bytes());
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(7 + 64);
        hex.push_str("sha256:");
        for byte in digest {
            use std::fmt::Write as _;
            write!(hex, "{byte:02x}").unwrap();
        }
        hex
    }

    fn guide_manifest(id: &str, guides: &str) -> String {
        format!(
            r#"{{"apiVersion":2,"id":"{id}","version":"0.1.0","description":"guide fixture",
                "resources":{{"imSetupGuides":{guides}}}}}"#
        )
    }

    /// A panel whose plugin catalog would provide `directory` as the user config dir,
    /// without loading any Wasm plugin.
    fn guide_app(directory: &tempfile::TempDir) -> App {
        init_theme();
        let mut app = new_app();
        crate::tui_plugins::set_user_config_dir(&mut app, Some(directory.path().to_path_buf()));
        app
    }

    /// Settle a guide fetch. The tests open the panel without a runtime, so the
    /// loader has already delivered its result; one poll drains it.
    fn settle_guide(app: &mut App) {
        if is_animating(app) {
            poll(app);
        }
        assert!(!is_animating(app), "the guide fetch settles in one poll");
    }

    /// The painted dock at a terminal size, the way the TUI draws it.
    fn frame_text(app: &App, width: u16, height: u16) -> String {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let mut frame = terminal.get_frame();
        crate::draw(app, &[], 0, &mut frame, crate::ImageProtocol::Off);
        let buffer = frame.buffer_mut().clone();
        (0..height)
            .map(|row| {
                (0..width)
                    .map(|column| buffer[(column, row)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The panel rows at the level budget a terminal of `height` rows leaves.
    fn bounded_panel_text(app: &App, width: u16, height: u16) -> String {
        let max_rows = usize::from(height);
        render_panel(app, width, max_rows)
            .expect("panel")
            .lines
            .into_iter()
            .take(max_rows)
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn only_the_guide_flag_reads_a_package() {
        let directory = tempfile::tempdir().unwrap();
        install_guide_package(
            &directory,
            "guide-pack",
            &guide_manifest("guide-pack", r#"{"telegram":"Package Telegram steps."}"#),
        );
        let mut app = guide_app(&directory);

        // Native `/im` and `/im <platform>` never opt in: no fetch is scheduled.
        assert!(handle_command(&mut app, "/im"));
        assert!(!is_animating(&app));
        assert!(ui(&app).guide.loading.is_none());
        assert!(cancel(&mut app));
        assert!(handle_command(&mut app, "/im telegram"));
        assert!(accepts_paste(&app));
        assert!(!is_animating(&app));
        assert!(ui(&app).guide.loading.is_none());

        // A guide needs a named platform.
        let mut app = guide_app(&directory);
        assert!(handle_command(&mut app, "/im --guide guide-pack"));
        assert!(app.im_setup.is_none());
        let mut app = guide_app(&directory);
        assert!(handle_command(&mut app, "/im telegram --guide"));
        assert!(app.im_setup.is_none());
        // The order is literal: the platform comes first.
        let mut app = guide_app(&directory);
        assert!(handle_command(&mut app, "/im --guide guide-pack telegram"));
        assert!(app.im_setup.is_none());
        let mut app = guide_app(&directory);
        assert!(handle_command(&mut app, "/im telegram --guide ../escape"));
        assert!(app.im_setup.is_none());

        // The explicit opt-in schedules one fetch for the selected platform.
        let mut app = guide_app(&directory);
        assert!(handle_command(&mut app, "/im telegram --guide guide-pack"));
        assert!(is_animating(&app));
        assert!(ui(&app).guide.is_loading());
        assert_eq!(ui(&app).platform().key, "telegram");
    }

    #[test]
    fn the_poll_shows_the_verified_guide_for_the_selected_platform() {
        let directory = tempfile::tempdir().unwrap();
        install_guide_package(
            &directory,
            "guide-pack",
            &guide_manifest(
                "guide-pack",
                r#"{"telegram":"Install the example adapter first.","discord":"Discord package steps."}"#,
            ),
        );
        let mut app = guide_app(&directory);
        assert!(handle_command(&mut app, "/im telegram --guide guide-pack"));
        settle_guide(&mut app);

        let text = frame_text(&app, 100, 30);
        assert!(
            text.contains("Install the example adapter first."),
            "{text}"
        );
        // The built-in instructions stay visible with the package text.
        assert!(text.contains("Create a Telegram bot"), "{text}");
        assert!(!text.contains("Discord package steps."), "{text}");
        assert!(diagnostics(&app).next().is_none());
    }

    #[test]
    fn leaving_a_loaded_guide_for_another_platform_drops_it_at_once() {
        let directory = tempfile::tempdir().unwrap();
        // Only Telegram declares a guide; Discord must fall back to its own steps.
        install_guide_package(
            &directory,
            "guide-pack",
            &guide_manifest("guide-pack", r#"{"telegram":"Telegram package steps."}"#),
        );
        let mut app = guide_app(&directory);
        assert!(handle_command(&mut app, "/im telegram --guide guide-pack"));
        settle_guide(&mut app);
        assert!(ui(&app).guide.for_platform("telegram").is_some());

        handle_key(&mut app, key(KeyCode::Esc));
        handle_key(&mut app, key(KeyCode::Down));
        handle_key(&mut app, key(KeyCode::Enter));
        // Before the second fetch settles the first platform's text is already gone.
        assert!(ui(&app).guide.for_platform("discord").is_none());
        assert!(ui(&app).guide.for_platform("telegram").is_none());
        settle_guide(&mut app);
        let text = frame_text(&app, 100, 30);
        assert!(!text.contains("Telegram package steps."), "{text}");
        assert!(text.contains("No package guide."), "{text}");
        assert!(text.contains("Create a Discord bot"), "{text}");
    }

    #[test]
    fn unsafe_guide_text_is_never_drawn() {
        let directory = tempfile::tempdir().unwrap();
        install_guide_package(
            &directory,
            "guide-pack",
            &guide_manifest(
                "guide-pack",
                r#"{"telegram":"Create a bot.\nThen paste \u001b]52;c;YQ==\u0007."}"#,
            ),
        );
        let mut app = guide_app(&directory);
        assert!(handle_command(&mut app, "/im telegram --guide guide-pack"));
        settle_guide(&mut app);
        let text = frame_text(&app, 100, 30);
        assert!(!text.contains('\u{1b}'), "{text:?}");
        assert!(!text.contains('\u{7}'), "{text:?}");
        assert!(!text.contains("]52;"), "{text:?}");
        assert!(text.contains("Create a Telegram bot"), "{text}");
    }

    #[test]
    fn disabled_or_changed_packages_fall_back_to_the_built_in_steps() {
        let directory = tempfile::tempdir().unwrap();
        let root = install_guide_package(
            &directory,
            "guide-pack",
            &guide_manifest("guide-pack", r#"{"telegram":"Package Telegram steps."}"#),
        );
        // Changed bytes after installation: the guide must not be read.
        std::fs::write(
            root.join("plugin.json"),
            guide_manifest("guide-pack", r#"{"telegram":"Tampered steps."}"#),
        )
        .unwrap();
        let mut app = guide_app(&directory);
        assert!(handle_command(&mut app, "/im telegram --guide guide-pack"));
        settle_guide(&mut app);
        let text = frame_text(&app, 100, 30);
        assert!(!text.contains("Tampered steps."), "{text}");
        assert!(!text.contains("Package Telegram steps."), "{text}");
        assert!(text.contains("No package guide."), "{text}");
        assert!(text.contains("Create a Telegram bot"), "{text}");

        // A disabled package is equally unavailable.
        {
            use vanora_core::runtime::plugins::{read_plugins_lock, write_plugins_lock};
            let mut lock = read_plugins_lock(directory.path()).unwrap();
            lock.plugins.get_mut("guide-pack").unwrap().enabled = false;
            write_plugins_lock(directory.path(), &lock).unwrap();
        }
        let mut app = guide_app(&directory);
        assert!(handle_command(&mut app, "/im telegram --guide guide-pack"));
        settle_guide(&mut app);
        let text = frame_text(&app, 100, 30);
        assert!(text.contains("No package guide."), "{text}");
        assert!(text.contains("Create a Telegram bot"), "{text}");
    }

    #[test]
    fn a_maximum_guide_keeps_the_built_in_steps_on_a_narrow_frame() {
        let directory = tempfile::tempdir().unwrap();
        // A valid guide at the 512-byte limit, long enough to fill the dock.
        let guide = format!("{}xy", "abcd ".repeat(512 / 5));
        let manifest = guide_manifest(
            "guide-pack",
            &serde_json::json!({ "telegram": guide }).to_string(),
        );
        install_guide_package(&directory, "guide-pack", &manifest);
        let mut app = guide_app(&directory);
        assert!(handle_command(&mut app, "/im telegram --guide guide-pack"));
        settle_guide(&mut app);
        assert!(ui(&app).guide.for_platform("telegram").is_some());

        // 40 columns × 24 rows: the dock clips from the bottom, so the built-in
        // steps and the controls must still be painted.
        let text = bounded_panel_text(&app, 40, 24);
        assert!(text.lines().count() <= 24, "{text}");
        assert!(text.contains("Create a Telegram bot"), "{text}");
        for step in setup::platform("telegram").unwrap().steps {
            let first_words = step
                .split_whitespace()
                .take(3)
                .collect::<Vec<_>>()
                .join(" ");
            assert!(
                text.contains(&first_words),
                "{first_words:?} missing from\n{text}"
            );
        }
        assert!(text.contains("Enter I have the credentials"), "{text}");
        // The untruncated guide still fits below the steps on a taller terminal.
        let tall = bounded_panel_text(&app, 100, 60);
        assert!(tall.contains("xy"), "the guide is shown in full:\n{tall}");
    }

    #[test]
    fn the_steps_go_forward_and_back() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut app = test_app(&directory);
        let text = panel_text(&app, 120);
        assert!(text.contains("Telegram"), "{text}");
        assert!(text.contains("Discord"), "{text}");

        handle_key(&mut app, key(KeyCode::Down));
        handle_key(&mut app, key(KeyCode::Enter));
        assert!(accepts_paste(&app));
        handle_key(&mut app, key(KeyCode::F(1)));
        let text = panel_text(&app, 120);
        assert!(text.contains("Message Content Intent"), "{text}");
        handle_key(&mut app, key(KeyCode::Enter));
        let text = panel_text(&app, 120);
        assert!(text.contains("Bot token"), "{text}");
        assert!(!text.contains("Message Content Intent"), "{text}");
        handle_key(&mut app, key(KeyCode::Esc));
        let text = panel_text(&app, 120);
        assert!(text.contains("→ 2 Discord"), "{text}");
        handle_key(&mut app, key(KeyCode::Esc));
        assert!(app.im_setup.is_none());
    }

    #[test]
    fn secrets_render_as_bullets() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut app = test_app(&directory);
        handle_key(&mut app, key(KeyCode::Enter));
        assert_eq!(paste_focus(&app), Some(0));
        let secret = "123456789:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw";
        if let Some(ui) = app.im_setup.as_mut() {
            ui.form[0].input = LineEditor::default();
        }
        assert!(handle_paste(&mut app, secret));
        let text = panel_text(&app, 120);
        assert!(!text.contains("AAHdqTc"), "{text}");
        assert!(text.contains("••••"), "{text}");
        assert!(
            text.contains(&format!("{} characters", secret.len())),
            "{text}"
        );
    }

    #[test]
    fn manual_pairing_saves_a_new_account_but_requires_consent_to_add_an_owner() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("im.json");
        let mut app = test_app(&directory);
        // Start at the offline fallback so the real key and save paths can run
        // without a Telegram account, a daemon, or credentials on this machine.
        let pair = |app: &mut App, id: &str| {
            handle_key(app, key(KeyCode::Enter));
            let ui = app.im_setup.as_mut().unwrap();
            ui.storage = SecretStorage::ConfigFile;
            ui.form[0].input = LineEditor::default();
            assert!(handle_paste(
                app,
                "123456789:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw"
            ));
            handle_key(app, key(KeyCode::F(2)));
            let ui = app.im_setup.as_mut().unwrap();
            ui.step = Step::Pair;
            ui.pairing = Some(Pairing {
                probe: None,
                code: setup::pairing_code(),
                instance: None,
                state: PairState::Stopped("Offline".to_owned()),
                log: Vec::new(),
                hint: None,
                manual: None,
                manual_error: None,
            });
            handle_key(app, key(KeyCode::Char('m')));
            assert!(handle_paste(app, id));
            handle_key(app, key(KeyCode::Enter));
        };
        pair(&mut app, "123");
        let saved = setup::inspect(&path);
        assert_eq!(saved.owners, ["telegram:123"]);
        let channel = saved
            .channel_for(setup::platform("telegram").unwrap())
            .unwrap();
        assert!(channel.managed && channel.enabled);
        assert!(!channel.env.contains_key("TELEGRAM_BOT_TOKEN"));
        pair(&mut app, "456");
        assert_eq!(setup::inspect(&path), saved);
        handle_key(&mut app, key(KeyCode::Enter));
        assert_eq!(
            setup::inspect(&path).owners,
            ["telegram:123", "telegram:456"]
        );
    }

    #[test]
    fn wrapped_check_error_is_selectable_for_copying_in_the_panel() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = test_app(&directory);
        let message = "Missing credentials. Paste the entire token alongside the application ID.";
        let ui = app.im_setup.as_mut().unwrap();
        ui.choose(setup::platform("telegram").unwrap());
        ui.step = Step::CheckFailed {
            message: message.to_owned(),
        };

        let backend = ratatui::backend::TestBackend::new(42, 20);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let mut frame = terminal.get_frame();
        let rows = crate::draw(&app, &[], 0, &mut frame, crate::ImageProtocol::Off);
        let hit = crate::feedback::draw(&mut frame, &app, 0, &rows).unwrap();
        assert_eq!(hit.text, message);
        let buffer = frame.buffer_mut();
        for fragment in ["Missing", "alongside"] {
            let row = (0..20)
                .find(|&y| {
                    (0..42)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                        .contains(fragment)
                })
                .expect("visible error text");
            assert!(
                hit.area.contains((5, row).into()),
                "{fragment} is not selectable"
            );
        }
    }

    #[test]
    fn untrusted_validation_and_status_text_is_sanitized_before_rendering() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut app = test_app(&directory);
        let payload = "bad \x1b[31mred\x1b]52;c;YQ==\x07 text";

        {
            let setup_ui = app.im_setup.as_mut().expect("panel");
            setup_ui.existing.problem = Some(payload.to_owned());
        }
        let text = panel_text(&app, 120);
        assert!(!text.contains('\x1b'), "{text:?}");
        assert!(!text.contains('\x07'), "{text:?}");

        {
            let setup_ui = app.im_setup.as_mut().expect("panel");
            setup_ui.choose(setup::platform("telegram").expect("telegram"));
            setup_ui.step = Step::Credentials;
            setup_ui.form_error = Some(payload.to_owned());
        }
        let text = panel_text(&app, 120);
        assert!(!text.contains('\x1b'), "{text:?}");
        assert!(!text.contains('\x07'), "{text:?}");

        {
            let setup_ui = app.im_setup.as_mut().expect("panel");
            setup_ui.step = Step::CheckFailed {
                message: payload.to_owned(),
            };
        }
        let text = panel_text(&app, 120);
        assert!(!text.contains('\x1b'), "{text:?}");
        assert!(!text.contains('\x07'), "{text:?}");

        {
            let setup_ui = app.im_setup.as_mut().expect("panel");
            setup_ui.verified = Some(Verified {
                identity: "@bot\x1b[32m".to_owned(),
                telegram_username: Some("bot\x1b[31m".to_owned()),
                discord_invite: Some("https://discord.gg/a\x1b]52;c;YQ==\x07".to_owned()),
                notes: vec![payload.to_owned()],
                ..Verified::default()
            });
            setup_ui.pairing = Some(Pairing {
                probe: None,
                code: "123456".to_owned(),
                instance: None,
                state: PairState::Stopped(payload.to_owned()),
                log: vec![payload.to_owned()],
                hint: None,
                manual: None,
                manual_error: Some(payload.to_owned()),
            });
            setup_ui.step = Step::Pair;
        }
        let text = panel_text(&app, 120);
        assert!(!text.contains('\x1b'), "{text:?}");
        assert!(!text.contains('\x07'), "{text:?}");

        {
            let setup_ui = app.im_setup.as_mut().expect("panel");
            setup_ui.step = Step::Review {
                error: Some(payload.to_owned()),
            };
        }
        let text = panel_text(&app, 120);
        assert!(!text.contains('\x1b'), "{text:?}");
        assert!(!text.contains('\x07'), "{text:?}");
    }

    #[test]
    fn editing_or_pasting_credentials_clears_stale_verification_and_owners() {
        init_theme();
        let mut app = App::new("openai", None, "gpt-4o", String::new(), None);
        open(&mut app, PathBuf::from("/tmp/im.toml"), None, None);
        let stale = |ui: &mut ImSetupUi, owner: &str| {
            ui.verified = Some(Verified {
                identity: "@old_bot".to_owned(),
                ..Verified::default()
            });
            ui.owners.push(PairedOwner {
                entry: owner.to_owned(),
                name: None,
            });
        };
        {
            let ui = app.im_setup.as_mut().expect("panel");
            ui.choose(setup::platform("telegram").expect("telegram"));
            ui.step = Step::Credentials;
            stale(ui, "owner-1");
        }
        assert!(handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)
        ));
        {
            let ui = app.im_setup.as_mut().expect("panel");
            ui.step = Step::Review { error: None };
        }
        let text = panel_text(&app, 120);
        assert!(!text.contains("@old_bot"), "{text}");
        assert!(!text.contains("owner-1"), "{text}");
        {
            let ui = app.im_setup.as_mut().expect("panel");
            ui.step = Step::Credentials;
            stale(ui, "owner-2");
        }
        assert!(handle_paste(&mut app, "new-token"));
        {
            let ui = app.im_setup.as_mut().expect("panel");
            ui.step = Step::Review { error: None };
        }
        let text = panel_text(&app, 120);
        assert!(!text.contains("@old_bot"), "{text}");
        assert!(!text.contains("owner-2"), "{text}");
    }
}
