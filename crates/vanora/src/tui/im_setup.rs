//! `/im`: a step-by-step panel that connects a chat app to Vanora.
//!
//! The panel walks one platform through six steps: pick the platform, create
//! the bot, enter its credentials, check them with the platform, pair the owner
//! by messaging the bot a one-time code, and save. `crate::im::setup` owns the
//! platform knowledge, the checks, the adapter probe, and the configuration
//! file; this module owns the keys and the rows.

use std::{collections::BTreeMap, path::PathBuf, time::Instant};

use crate::im::setup::{
    self, Existing, Field, FieldKind, PLATFORMS, Platform, Probe, ProbeEvent, Saved, SecretStorage,
    SetupPlan, Verified,
};
use crate::runtime::plugins::ImSetupGuide;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{style::Modifier, text::Line};
use tokio::sync::oneshot;
use unicode_segmentation::UnicodeSegmentation;

use super::{
    App, LineEditor, PromptAutocompleteItem, clear_submitted_command, display_width,
    normalize_bracketed_paste, sanitize_single_line, sanitize_terminal_text, theme, widgets::text,
};

/// Log lines the pairing step keeps from the adapter.
const MAX_LOG_LINES: usize = 4;
/// Messages without the code the pairing step lists.
const MAX_IGNORED: usize = 3;
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const STEP_TITLES: [&str; 6] = [
    "Platform",
    "Create bot",
    "Credentials",
    "Check",
    "Pair",
    "Save",
];

pub(crate) struct ImSetupUi {
    config_path: PathBuf,
    existing: Existing,
    platform: Option<&'static Platform>,
    step: Step,
    form: Vec<FieldInput>,
    focus: usize,
    form_error: Option<String>,
    verified: Option<Verified>,
    pairing: Option<Pairing>,
    /// Owners paired in this run, in the order they paired.
    owners: Vec<PairedOwner>,
    storage: SecretStorage,
    saved: Option<Saved>,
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
    Guide,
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
    Done,
}

impl Step {
    /// The index into [`STEP_TITLES`].
    fn number(&self) -> usize {
        match self {
            Self::Platform { .. } => 0,
            Self::Guide => 1,
            Self::Credentials => 2,
            Self::Checking { .. } | Self::CheckFailed { .. } => 3,
            Self::Pair => 4,
            Self::Review { .. } | Self::Done => 5,
        }
    }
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
    ignored: Vec<String>,
    manual: Option<LineEditor>,
    manual_error: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
enum PairState {
    Starting,
    Waiting,
    Paired,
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
    open(app, crate::im::ImConfig::default_path(), platform, guide);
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
            if crate::runtime::plugins::validate_package_id(id).is_err() {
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
        config_path,
        existing,
        platform: None,
        step: Step::Platform { selected },
        form: Vec::new(),
        focus: 0,
        form_error: None,
        verified: None,
        pairing: None,
        owners: Vec::new(),
        storage: SecretStorage::ConfigFile,
        saved: None,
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
            let outcome = match crate::runtime::plugins::read_installed_im_setup_guide(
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
            self.focus = 0;
            self.verified = None;
            self.owners.clear();
        }
        self.platform = Some(platform);
        self.form_error = None;
        self.step = Step::Guide;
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

    /// Owners who can use this bot once it is saved: those the file lists for
    /// it plus those paired now.
    fn known_owners(&self) -> usize {
        self.existing_owners().len() + self.owners.len()
    }

    fn start_check(&mut self) {
        let platform = self.platform();
        if let Err(error) = crate::im::config::adapter_program(platform.adapter) {
            self.step = Step::CheckFailed {
                message: sanitize_terminal_text(&format!("{error:#}")),
            };
            return;
        }
        let values = self.values();
        let (sender, result) = oneshot::channel();
        tokio::spawn(async move {
            let _ = sender.send(setup::verify(platform, &values).await);
        });
        self.step = Step::Checking { result };
    }

    fn start_pairing(&mut self) {
        let platform = self.platform();
        let mut env = self.values();
        for (name, value) in platform.presets {
            env.insert((*name).to_owned(), (*value).to_owned());
        }
        if let Some(verified) = &self.verified {
            env.extend(verified.learned.clone());
        }
        let (probe, state) = match Probe::adapter(platform.adapter, env) {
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
            code: setup::pairing_code(),
            instance: None,
            state: if !self.owners.is_empty() && state == PairState::Starting {
                PairState::Paired
            } else {
                state
            },
            log: Vec::new(),
            hint: None,
            ignored: Vec::new(),
            manual,
            manual_error: None,
        });
        self.step = Step::Pair;
    }

    fn stop_pairing(&mut self) {
        if let Some(pairing) = self.pairing.as_mut() {
            pairing.probe = None;
        }
    }

    fn instance(&self) -> String {
        self.pairing
            .as_ref()
            .and_then(|pairing| pairing.instance.clone())
            .unwrap_or_else(|| self.platform().default_instance().to_owned())
    }

    fn add_owner(&mut self, entry: String, name: Option<String>) -> bool {
        if self.existing.owners.contains(&entry)
            || self.owners.iter().any(|owner| owner.entry == entry)
        {
            return false;
        }
        self.owners.push(PairedOwner { entry, name });
        true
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
            Step::Platform { .. } => "IM setup · ↑/↓ choose · Enter continue · Esc close",
            Step::Guide => "IM setup · Enter continue · Esc back",
            Step::Credentials => "IM setup · ↑/↓ field · Enter next · Esc back",
            Step::Checking { .. } => "IM setup · checking the credentials · Esc back",
            Step::CheckFailed { .. } => "IM setup · Enter check again · Esc edit credentials",
            Step::Pair => "IM setup · send the code to the bot · Enter continue · Esc back",
            Step::Review { .. } => "IM setup · ↑/↓ choose · Enter save · Esc back",
            Step::Done => "IM setup · c copy command · Enter close",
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
    let mut changed = false;
    if let Step::Checking { result } = &mut ui.step {
        match result.try_recv() {
            Ok(Ok(verified)) => {
                ui.verified = Some(verified);
                ui.start_pairing();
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
            if message.sender.is_bot {
                return;
            }
            let Some(code) = ui.pairing.as_ref().map(|pairing| pairing.code.clone()) else {
                return;
            };
            let sender_name = message
                .sender
                .name
                .as_deref()
                .map(sanitize_single_line)
                .filter(|name| !name.is_empty());
            if setup::message_has_code(&message.text, &code) {
                let entry = setup::owner_entry(&ui.instance(), &message.sender.id);
                ui.add_owner(entry, sender_name);
                if let Some(pairing) = ui.pairing.as_mut() {
                    pairing.state = PairState::Paired;
                    if let Some(probe) = &pairing.probe {
                        probe.post(
                            message.chat.clone(),
                            "✅ Paired: you are an owner of this Vanora bot. Finish the setup in \
                             the terminal; once the bridge runs, message me to start a session.",
                        );
                    }
                }
            } else if let Some(pairing) = ui.pairing.as_mut() {
                let who = sender_name.unwrap_or_else(|| "someone".to_owned());
                let text = text::clip_text(&sanitize_single_line(&message.text), 40);
                pairing.ignored.push(format!(
                    "{who} ({}) sent \"{text}\" without the code",
                    sanitize_single_line(&message.sender.id)
                ));
                if pairing.ignored.len() > MAX_IGNORED {
                    pairing.ignored.remove(0);
                }
            }
        }
        ProbeEvent::Notice(notice) => {
            let level = match notice.level {
                crate::im::channel::NoticeLevel::Info => "info",
                crate::im::channel::NoticeLevel::Warn => "warning",
                crate::im::channel::NoticeLevel::Error => "error",
            };
            push_log(ui, format!("{level}: {}", notice.message));
        }
        ProbeEvent::Log(line) => push_log(ui, line),
        ProbeEvent::Stopped(error) => {
            if let Some(pairing) = ui.pairing.as_mut() {
                pairing.probe = None;
                if pairing.state != PairState::Paired {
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
        pairing.hint = Some(
            "Another program is reading this bot's messages. Stop `vanora serve --im` (or any \
             other bot using this token) while pairing.",
        );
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
            Step::Platform { .. } => [ui.existing.problem.as_deref(), None, None],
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
            .matches(&key, crate::tui::keymap::CLIPBOARD_PASTE_IMAGE)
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
    match &mut ui.step {
        Step::Platform { selected } => match key.code {
            KeyCode::Up | KeyCode::Char('k') => *selected = selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                *selected = (*selected + 1).min(PLATFORMS.len() - 1);
            }
            KeyCode::Home => *selected = 0,
            KeyCode::End => *selected = PLATFORMS.len() - 1,
            KeyCode::Char(digit @ '1'..='9') => {
                let index = digit as usize - '1' as usize;
                if index < PLATFORMS.len() {
                    ui.choose(&PLATFORMS[index]);
                }
            }
            KeyCode::Enter | KeyCode::Right => {
                let platform = &PLATFORMS[*selected];
                ui.choose(platform);
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                *status = "IM setup closed".to_owned();
                return false;
            }
            _ => {}
        },
        Step::Guide => match key.code {
            KeyCode::Enter | KeyCode::Right => ui.step = Step::Credentials,
            KeyCode::Esc | KeyCode::Left | KeyCode::Backspace => {
                let selected = PLATFORMS
                    .iter()
                    .position(|platform| std::ptr::eq(platform, ui.platform()))
                    .unwrap_or(0);
                ui.step = Step::Platform { selected };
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
            KeyCode::Up | KeyCode::Char('k') | KeyCode::Char('1') => {
                ui.storage = SecretStorage::ConfigFile;
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Char('2') => {
                ui.storage = SecretStorage::Environment;
            }
            KeyCode::Enter => match setup::save(&ui.config_path, &ui.plan()) {
                Ok(saved) => {
                    ui.saved = Some(saved);
                    ui.step = Step::Done;
                }
                Err(save_error) => {
                    ui.step = Step::Review {
                        error: Some(sanitize_terminal_text(&format!("{save_error:#}"))),
                    };
                }
            },
            KeyCode::Esc | KeyCode::Left => ui.start_pairing(),
            _ => {}
        },
        Step::Done => match key.code {
            KeyCode::Char('c') => {
                ui.copy_request = Some((
                    setup::serve_command(&ui.config_path),
                    "bridge start command",
                ));
            }
            KeyCode::Enter | KeyCode::Esc | KeyCode::Char('q') => {
                *status = sanitize_terminal_text(&format!(
                    "IM setup saved · start the bridge with `{}`",
                    setup::serve_command(&ui.config_path)
                ));
                return false;
            }
            _ => {}
        },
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
            ui.step = Step::Guide;
        }
        KeyCode::Enter => {
            let Some(input) = ui.form.get(ui.focus) else {
                return;
            };
            if let Err(message) = setup::check_field(input.field, &input.input) {
                ui.form_error = Some(sanitize_terminal_text(&message));
                return;
            }
            if ui.focus < last {
                ui.focus += 1;
                ui.form_error = None;
                return;
            }
            match setup::check_values(ui.platform(), &ui.values()) {
                Ok(()) => {
                    ui.form_error = None;
                    ui.start_check();
                }
                Err((env, message)) => {
                    if let Some(index) = ui.form.iter().position(|input| input.field.env == env) {
                        ui.focus = index;
                    }
                    ui.form_error = Some(sanitize_terminal_text(&message));
                }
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
                pairing.state = PairState::Paired;
                ui.add_owner(setup::owner_entry(&instance, &id), None);
            }
            _ => {
                edit_manual_owner(pairing, |input| edit_field_key(input, key));
            }
        }
        return;
    }
    match key.code {
        KeyCode::Enter | KeyCode::Right => {
            if ui.known_owners() > 0 {
                ui.stop_pairing();
                ui.step = Step::Review { error: None };
            } else if let Some(pairing) = ui.pairing.as_mut() {
                pairing.manual_error = Some(
                    "Pair an owner first: send the code to the bot, or press m to type your ID."
                        .to_owned(),
                );
            }
        }
        KeyCode::Char('m') => {
            pairing.manual = Some(LineEditor::default());
            pairing.manual_error = None;
        }
        KeyCode::Char('r') if matches!(pairing.state, PairState::Stopped(_)) => ui.start_pairing(),
        KeyCode::Char('c') => ui.copy_request = ui.pairing_copy_text(),
        KeyCode::Esc | KeyCode::Left => {
            ui.stop_pairing();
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
        is_directory: false,
    });
    super::rank_prompt_autocomplete_items(prefix, items)
}

impl ImSetupUi {}

fn is_animating_ui(ui: &ImSetupUi) -> bool {
    matches!(ui.step, Step::Checking { .. })
        || ui.guide.is_loading()
        || (matches!(ui.step, Step::Pair)
            && ui.pairing.as_ref().is_some_and(|pairing| {
                matches!(pairing.state, PairState::Starting | PairState::Waiting)
            }))
}

/// The panel rows, framed like the login panel: a blank row first and last.
pub(super) fn render_panel(app: &App, width: u16, max_rows: usize) -> Option<Vec<Line<'static>>> {
    let ui = app.im_setup.as_ref()?;
    let width = usize::from(width.max(20));
    let mut rows = Rows::new(width);
    rows.blank();
    let title = match ui.platform {
        Some(platform) if !matches!(ui.step, Step::Platform { .. }) => {
            format!("── Connect {} to Vanora ──", platform.name)
        }
        _ => "── Connect a chat app to Vanora ──".to_owned(),
    };
    rows.styled(theme::fg("accent"), &title);
    let title_end = rows.lines.len();
    rows.progress(ui.step.number());
    rows.blank();
    match &ui.step {
        Step::Platform { selected } => {
            rows.text("Which chat app should reach Vanora? The bot you set up answers only you.");
            rows.blank();
            if max_rows < rows.lines.len() + PLATFORMS.len() {
                rows.lines.truncate(title_end);
            }
            let visible = max_rows.saturating_sub(rows.lines.len()).max(1);
            render_platforms(ui, *selected, visible, &mut rows);
        }
        Step::Guide => render_guide(ui, max_rows, &mut rows),
        Step::Credentials => render_credentials(ui, &mut rows),
        Step::Checking { .. } => {
            rows.text(&format!(
                "{} Checking the credentials with {}…",
                ui.spinner(),
                ui.platform().name
            ));
        }
        Step::CheckFailed { message } => {
            rows.wrapped(theme::fg("error"), "✗ ", &sanitize_terminal_text(message));
            rows.blank();
            rows.hint("Enter check again · e edit credentials · Esc back");
        }
        Step::Pair => render_pair(ui, &mut rows),
        Step::Review { error } => render_review(ui, error.as_deref(), &mut rows),
        Step::Done => render_done(ui, &mut rows),
    }
    rows.blank();
    Some(rows.lines)
}

fn render_platforms(ui: &ImSetupUi, selected: usize, visible: usize, rows: &mut Rows) {
    // Room for the name and the `✓` that marks a configured channel.
    let name_width = PLATFORMS
        .iter()
        .map(|platform| display_width(platform.name) + 2)
        .max()
        .unwrap_or(0);
    let start = selected
        .saturating_sub(visible / 2)
        .min(PLATFORMS.len().saturating_sub(visible));
    let mut any_configured = false;
    for (index, platform) in PLATFORMS.iter().enumerate() {
        let configured = ui.existing.channels.iter().any(|channel| {
            channel.adapter.as_deref() == Some(platform.adapter) && channel.name == platform.adapter
        });
        any_configured |= configured;
        if index < start || index - start >= visible {
            continue;
        }
        let name = if configured {
            format!("{} ✓", platform.name)
        } else {
            platform.name.to_owned()
        };
        let label = format!(
            "{} {name}{}  {}",
            index + 1,
            " ".repeat(name_width.saturating_sub(display_width(&name))),
            platform.summary
        );
        rows.select(&label, index == selected);
    }
    rows.blank();
    if any_configured {
        rows.muted("✓ already configured; choosing it again updates that channel.");
    }
    let path = display_path(&ui.existing.path);
    match (&ui.existing.problem, ui.existing.exists) {
        (Some(problem), _) => rows.wrapped(
            theme::fg("warning"),
            "⚠ ",
            &format!(
                "{path}: {}. Fix or move the file before saving.",
                sanitize_terminal_text(problem)
            ),
        ),
        (None, true) => rows.muted(&format!(
            "Config {path} · {} channel(s), {} owner(s)",
            ui.existing.channels.len(),
            ui.existing.owners.len()
        )),
        (None, false) => rows.muted(&format!("Config {path} · will be created")),
    }
    rows.hint("↑/↓ or 1-5 choose · Enter continue · Esc close");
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
        rows.wrapped(theme::fg("error"), "✗ ", &sanitize_terminal_text(error));
    }
    rows.blank();
    rows.hint("Type or paste · ↑/↓ field · Enter next, then check · Esc back");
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
    rows.styled(theme::fg("success"), &format!("✓ Connected to {bot}"));
    if let Some(verified) = &ui.verified {
        for note in &verified.notes {
            rows.wrapped(theme::fg("warning"), "  ⚠ ", &sanitize_terminal_text(note));
        }
    }
    rows.blank();
    let Some(pairing) = &ui.pairing else {
        return;
    };
    rows.text("Now pair your own account, so only you can drive Vanora through this bot.");
    rows.text(&format!("Send this code to {bot} from your account:"));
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
                "DM the bot, or mention it in a server channel. It must share a server with you; \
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
        PairState::Paired => {}
        PairState::Stopped(message) => {
            rows.wrapped(
                theme::fg("error"),
                "✗ ",
                &format!("The adapter stopped: {}", sanitize_terminal_text(message)),
            );
        }
    }
    for owner in &ui.owners {
        let name = owner
            .name
            .as_deref()
            .map(|name| format!("{} · ", sanitize_single_line(name)))
            .unwrap_or_default();
        rows.styled(
            theme::fg("success"),
            &format!("✓ Owner {name}{}", sanitize_single_line(&owner.entry)),
        );
    }
    let existing_owners = ui.existing_owners();
    if !existing_owners.is_empty() {
        rows.muted(&format!(
            "  Already owners in the config: {}",
            sanitize_single_line(&existing_owners.join(", "))
        ));
    }
    for ignored in &pairing.ignored {
        rows.muted(&format!("  · {}", sanitize_terminal_text(ignored)));
    }
    if !pairing.log.is_empty() {
        for line in &pairing.log {
            rows.line(text::line(vec![text::span(
                theme::fg("dim"),
                text::clip_text(&format!("  │ {}", sanitize_terminal_text(line)), rows.width),
            )]));
        }
    }
    if let Some(hint) = pairing.hint {
        rows.wrapped(theme::fg("warning"), "  ⚠ ", hint);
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
    if let Some(error) = &pairing.manual_error {
        rows.wrapped(theme::fg("error"), "✗ ", &sanitize_terminal_text(error));
    }
    rows.blank();
    if pairing.manual.is_some() {
        rows.hint("Enter add owner · Esc cancel");
    } else {
        let mut hints = Vec::new();
        if ui.known_owners() > 0 {
            hints.push("Enter continue");
        }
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
    rows.text("Review and save:");
    rows.blank();
    let path = display_path(&ui.existing.path);
    let file = if ui.existing.exists {
        format!("{path} · updated, backup kept")
    } else {
        format!("{path} · new file")
    };
    let channel = match ui.existing.channel_for(platform) {
        Some(_) => format!("{} · replaces the existing channel", plan.channel_name()),
        None => format!("{} · new channel", plan.channel_name()),
    };
    let mut owners = ui
        .owners
        .iter()
        .map(|owner| match &owner.name {
            Some(name) => format!("{} ({name})", owner.entry),
            None => owner.entry.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let existing_owners = ui.existing_owners().len();
    if existing_owners > 0 {
        if !owners.is_empty() {
            owners.push_str(" · ");
        }
        owners.push_str(&format!("{existing_owners} already listed"));
    }
    for (label, value) in [
        ("File", file),
        ("Channel", channel),
        ("Bot", ui.bot_name()),
        ("Owners", sanitize_single_line(&owners)),
    ] {
        rows.line(text::line(vec![
            text::span(theme::fg("muted"), format!("  {label:<9}")),
            text::span(
                theme::fg("text"),
                text::clip_text(&value, rows.width.saturating_sub(11)),
            ),
        ]));
    }
    rows.blank();
    rows.text("Where should the credentials live?");
    let secrets = platform
        .fields
        .iter()
        .filter(|field| field.kind == FieldKind::Secret)
        .filter(|field| plan.values.contains_key(field.env))
        .map(|field| field.env)
        .collect::<Vec<_>>()
        .join(", ");
    rows.select(
        "1 In im.json              simplest; the file stays in your home folder",
        ui.storage == SecretStorage::ConfigFile,
    );
    rows.select(
        "2 Environment variables   keeps them out of the file",
        ui.storage == SecretStorage::Environment,
    );
    if ui.storage == SecretStorage::Environment && !secrets.is_empty() {
        rows.wrapped(
            theme::fg("muted"),
            "    ",
            &format!("You set {secrets} before starting Vanora."),
        );
    }
    if let Some(error) = error {
        rows.blank();
        rows.wrapped(theme::fg("error"), "✗ ", &sanitize_terminal_text(error));
    }
    rows.blank();
    rows.hint("↑/↓ choose · Enter save · Esc back");
}

fn render_done(ui: &ImSetupUi, rows: &mut Rows) {
    let Some(saved) = &ui.saved else {
        return;
    };
    let path = display_path(&saved.path);
    let verb = if saved.created { "Created" } else { "Updated" };
    rows.styled(theme::fg("success"), &format!("✓ {verb} {path}"));
    if let Some(backup) = &saved.backup {
        rows.muted(&format!("  Previous version: {}", display_path(backup)));
    }
    rows.blank();
    let plan = ui.plan();
    let secrets = plan.environment_secrets();
    if !secrets.is_empty() {
        rows.text("Set the credentials in the shell that starts Vanora:");
        for name in &secrets {
            let line = if cfg!(windows) {
                format!("    $env:{name} = '…'")
            } else {
                format!("    export {name}='…'")
            };
            rows.styled(theme::fg("accent"), &line);
        }
        rows.blank();
    }
    rows.text(
        "Start Vanora with the bridge in the folder the agent should work in (restart it if it \
         is already running):",
    );
    rows.line(text::line(vec![
        text::span(theme::fg("text"), "    "),
        text::span(
            theme::fg("accent").add_modifier(Modifier::BOLD),
            sanitize_terminal_text(&setup::serve_command(&ui.config_path)),
        ),
    ]));
    rows.blank();
    rows.wrapped(
        theme::fg("muted"),
        "",
        &format!(
            "Then message {}. Send /help in the chat for the commands; tool permission requests \
             arrive there as buttons.",
            ui.bot_name()
        ),
    );
    rows.blank();
    rows.hint("c copy command · Enter close");
}

/// Rows clipped and wrapped to the panel width.
struct Rows {
    lines: Vec<Line<'static>>,
    width: usize,
}

impl Rows {
    fn new(width: usize) -> Self {
        Self {
            lines: Vec::new(),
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

    /// `✓ Platform › ✓ Create bot › ● Credentials › Check …`, or a compact
    /// `Step 3 of 6 · Credentials` when that does not fit.
    fn progress(&mut self, current: usize) {
        let mut spans = Vec::new();
        let mut used = 0;
        for (index, title) in STEP_TITLES.iter().enumerate() {
            if index > 0 {
                spans.push(text::span(theme::fg("dim"), " › "));
                used += 3;
            }
            let (style, label) = if index < current {
                (theme::fg("muted"), format!("✓ {title}"))
            } else if index == current {
                (
                    theme::fg("accent").add_modifier(Modifier::BOLD),
                    format!("● {title}"),
                )
            } else {
                (theme::fg("dim"), (*title).to_owned())
            };
            used += display_width(&label);
            spans.push(text::span(style, label));
        }
        if used <= self.width {
            self.lines.push(text::line(spans));
        } else {
            self.lines.push(text::line(vec![text::span(
                theme::fg("muted"),
                format!(
                    "Step {} of {} · {}",
                    current + 1,
                    STEP_TITLES.len(),
                    STEP_TITLES[current]
                ),
            )]));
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
        crate::tui::widgets::init_test_theme();
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn type_text(app: &mut App, text: &str) {
        for ch in text.chars() {
            assert!(handle_key(app, key(KeyCode::Char(ch))));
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
        crate::tui::draw(&app, &[], 0, &mut frame, crate::tui::ImageProtocol::Off);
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
        use crate::runtime::plugins::{LockedPluginEntry, PluginsLockFile, write_plugins_lock};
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
        crate::tui::tui_plugins::set_user_config_dir(
            &mut app,
            Some(directory.path().to_path_buf()),
        );
        app
    }

    #[test]
    fn the_command_parses_an_optional_platform() {
        init_theme();
        let mut app = new_app();
        assert!(!handle_command(&mut app, "/image x.png"));
        assert!(handle_command(&mut app, "/im irc"));
        assert!(app.im_setup.is_none());
        assert!(app.status.contains("telegram"), "{}", app.status);
        assert!(handle_command(&mut app, "/im discord"));
        let ui = ui(&app);
        assert!(matches!(ui.step, Step::Guide));
        assert_eq!(ui.platform().key, "discord");
    }

    /// Settle a guide fetch. The loader starts a blocking task when a runtime is
    /// available; here the test polls the panel until it settles either way.
    fn settle_guide(app: &mut App) {
        for _ in 0..2000 {
            if !is_animating(app) {
                return;
            }
            poll(app);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("the guide fetch never finished");
    }

    /// The painted dock at a terminal size, the way the TUI draws it.
    fn frame_text(app: &App, width: u16, height: u16) -> String {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let mut frame = terminal.get_frame();
        crate::tui::draw(app, &[], 0, &mut frame, crate::tui::ImageProtocol::Off);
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
    fn a_named_platform_opens_its_guide_on_a_fresh_app() {
        let directory = tempfile::tempdir().unwrap();
        install_guide_package(
            &directory,
            "guide-pack",
            &guide_manifest("guide-pack", r#"{"telegram":"Package Telegram steps."}"#),
        );
        // A fresh app with a guide-only package installed and no picker open.
        let mut app = guide_app(&directory);
        assert!(app.im_setup.is_none());
        assert!(handle_command(&mut app, "/im telegram"));
        let ui = ui(&app);
        assert!(matches!(ui.step, Step::Guide));
        assert_eq!(ui.platform().key, "telegram");
        // `/im telegram` never reads the package: only `--guide` does.
        assert!(!is_animating(&app));
        assert!(ui.guide.loading.is_none());
        let text = frame_text(&app, 100, 30);
        assert!(text.contains("Create a Telegram bot"), "{text}");
        assert!(!text.contains("Package Telegram steps."), "{text}");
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
        assert!(handle_command(&mut app, "/im telegram"));
        assert!(!is_animating(&app));
        assert!(ui(&app).guide.loading.is_none());

        // A guide needs a named platform.
        let mut app = guide_app(&directory);
        assert!(handle_command(&mut app, "/im --guide guide-pack"));
        assert!(app.im_setup.is_none());
        assert!(app.status.contains("--guide"), "{}", app.status);
        let mut app = guide_app(&directory);
        assert!(handle_command(&mut app, "/im telegram --guide"));
        assert!(app.im_setup.is_none());
        // The order is literal: the platform comes first.
        let mut app = guide_app(&directory);
        assert!(handle_command(&mut app, "/im --guide guide-pack telegram"));
        assert!(app.im_setup.is_none());
        assert!(app.status.contains("platform"), "{}", app.status);
        let mut app = guide_app(&directory);
        assert!(handle_command(&mut app, "/im telegram --guide ../escape"));
        assert!(app.im_setup.is_none());
        assert!(app.status.contains("Invalid plugin id"), "{}", app.status);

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
        assert!(text.contains("Setup guide from package"), "{text}");
        assert!(
            text.contains("Install the example adapter first."),
            "{text}"
        );
        // The built-in instructions stay below the package text.
        assert!(text.contains("Create a Telegram bot"), "{text}");
        assert!(!text.contains("Discord package steps."), "{text}");
        assert!(diagnostics(&app).next().is_none());
    }

    #[test]
    fn a_missing_package_guide_is_painted_in_the_create_bot_step() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = guide_app(&directory);
        assert!(handle_command(&mut app, "/im telegram --guide guide-pack"));
        settle_guide(&mut app);

        // With feedback unfocused the shared renderer draws only a generic
        // "focus message" control, so the explanation must be a panel row.
        assert!(
            !app.feedback_focused,
            "the default frame has no focused feedback"
        );
        let frame = frame_text(&app, 100, 30);
        assert!(frame.contains("No package guide."), "{frame}");
        assert!(frame.contains("guide-pack"), "{frame}");
        assert!(frame.contains("Create a Telegram bot"), "{frame}");
        // The note is platform-scoped and never names another platform.
        assert!(!frame.contains("Discord"), "{frame}");
        // The dock clips from the bottom, so nothing the step adds may sit below.
        assert!(frame.contains("Enter I have the credentials"), "{frame}");
    }

    #[test]
    fn backing_out_and_choosing_another_platform_never_shows_the_first_guide() {
        let directory = tempfile::tempdir().unwrap();
        install_guide_package(
            &directory,
            "guide-pack",
            &guide_manifest(
                "guide-pack",
                r#"{"telegram":"Telegram package steps.","discord":"Discord package steps."}"#,
            ),
        );
        let mut app = guide_app(&directory);
        assert!(handle_command(&mut app, "/im telegram --guide guide-pack"));
        settle_guide(&mut app);
        assert!(frame_text(&app, 100, 30).contains("Telegram package steps."));

        // Back to the list and on to Discord: only Discord's entry is shown.
        handle_key(&mut app, key(KeyCode::Esc));
        assert!(matches!(ui(&app).step, Step::Platform { .. }));
        handle_key(&mut app, key(KeyCode::Down));
        handle_key(&mut app, key(KeyCode::Enter));
        assert_eq!(ui(&app).platform().key, "discord");
        settle_guide(&mut app);
        let text = frame_text(&app, 100, 30);
        assert!(!text.contains("Telegram package steps."), "{text}");
        assert!(text.contains("Discord package steps."), "{text}");
        assert!(text.contains("Create a Discord bot"), "{text}");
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
        assert!(text.contains("No package guide."), "{text}");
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
            use crate::runtime::plugins::{read_plugins_lock, write_plugins_lock};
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
    fn no_plugins_keeps_native_instructions_and_says_why() {
        let mut app = new_app();
        init_theme();
        assert!(crate::tui::tui_plugins::user_config_dir(&app).is_none());
        assert!(handle_command(&mut app, "/im telegram --guide guide-pack"));
        assert!(!is_animating(&app));
        let frame = frame_text(&app, 100, 30);
        assert!(frame.contains("No package guide."), "{frame}");
        assert!(frame.contains("Plugins are disabled"), "{frame}");
        assert!(frame.contains("Create a Telegram bot"), "{frame}");
    }

    #[test]
    fn a_maximum_guide_keeps_the_built_in_steps_on_a_narrow_frame() {
        use crate::runtime::plugins::{MAX_IM_SETUP_GUIDE_BYTES, sanitize_im_setup_guide};
        let directory = tempfile::tempdir().unwrap();
        // A valid guide at the 512-byte limit, long enough to fill the dock.
        let guide = "abcd ".repeat(MAX_IM_SETUP_GUIDE_BYTES / 5);
        let guide = format!("{guide}xy");
        assert_eq!(guide.len(), MAX_IM_SETUP_GUIDE_BYTES);
        assert!(sanitize_im_setup_guide(&guide).is_ok());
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
        assert!(matches!(ui(&app).step, Step::Platform { selected: 0 }));
        let text = panel_text(&app, 120);
        assert!(text.contains("Telegram"), "{text}");
        assert!(text.contains("will be created"), "{text}");

        handle_key(&mut app, key(KeyCode::Down));
        handle_key(&mut app, key(KeyCode::Enter));
        assert!(matches!(ui(&app).step, Step::Guide));
        assert_eq!(ui(&app).platform().key, "discord");
        let text = panel_text(&app, 120);
        assert!(text.contains("Message Content Intent"), "{text}");

        handle_key(&mut app, key(KeyCode::Enter));
        assert!(matches!(ui(&app).step, Step::Credentials));
        handle_key(&mut app, key(KeyCode::Esc));
        assert!(matches!(ui(&app).step, Step::Guide));
        handle_key(&mut app, key(KeyCode::Esc));
        assert!(matches!(ui(&app).step, Step::Platform { selected: 1 }));
        handle_key(&mut app, key(KeyCode::Esc));
        assert!(app.im_setup.is_none());
        assert_eq!(app.status, "IM setup closed");
    }

    #[test]
    fn a_malformed_credential_stops_on_its_field() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut app = test_app(&directory);
        handle_key(&mut app, key(KeyCode::Char('1')));
        handle_key(&mut app, key(KeyCode::Enter));
        assert!(matches!(ui(&app).step, Step::Credentials));
        // Clear a value the test machine's environment may have filled in.
        handle_key(
            &mut app,
            KeyEvent {
                modifiers: KeyModifiers::CONTROL,
                ..key(KeyCode::Char('u'))
            },
        );
        handle_key(&mut app, key(KeyCode::End));
        handle_key(
            &mut app,
            KeyEvent {
                modifiers: KeyModifiers::CONTROL,
                ..key(KeyCode::Char('u'))
            },
        );
        type_text(&mut app, "not-a-token");
        handle_key(&mut app, key(KeyCode::Enter));
        assert!(matches!(ui(&app).step, Step::Credentials));
        let error = ui(&app).form_error.clone().expect("error");
        assert!(error.contains("BotFather"), "{error}");
        assert!(panel_text(&app, 120).contains("BotFather"));
    }

    #[test]
    fn credential_navigation_keeps_errors_until_a_grapheme_is_edited() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut app = test_app(&directory);
        handle_key(&mut app, key(KeyCode::Enter));
        handle_key(&mut app, key(KeyCode::Enter));
        let setup = app.im_setup.as_mut().unwrap();
        setup.form[0].input = LineEditor::at_end("e\u{301}x");
        setup.form_error = Some("Invalid credential".to_owned());

        assert!(handle_key(&mut app, key(KeyCode::Left)));
        assert_eq!(ui(&app).form_error.as_deref(), Some("Invalid credential"));
        assert!(handle_key(&mut app, key(KeyCode::Backspace)));
        assert_eq!(ui(&app).form[0].input, "x");
        assert!(ui(&app).form_error.is_none());
        assert!(crate::tui::focused_clipboard_text(&app).is_none());
    }

    #[test]
    fn secrets_render_as_bullets() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut app = test_app(&directory);
        handle_key(&mut app, key(KeyCode::Enter));
        handle_key(&mut app, key(KeyCode::Enter));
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
    fn pairing_by_code_adds_the_sender_as_an_owner() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut app = test_app(&directory);
        let setup_ui = app.im_setup.as_mut().expect("panel");
        setup_ui.choose(setup::platform("telegram").expect("telegram"));
        setup_ui.verified = Some(Verified {
            identity: "@vanora_bot".to_owned(),
            telegram_username: Some("vanora_bot".to_owned()),
            ..Verified::default()
        });
        setup_ui.pairing = Some(Pairing {
            probe: None,
            code: "482913".to_owned(),
            instance: None,
            state: PairState::Waiting,
            log: Vec::new(),
            hint: None,
            ignored: Vec::new(),
            manual: None,
            manual_error: None,
        });
        setup_ui.step = Step::Pair;
        let text = panel_text(&app, 120);
        assert!(text.contains("482913"), "{text}");
        assert!(
            text.contains("https://t.me/vanora_bot?start=482913"),
            "{text}"
        );

        let message = |id: &str, text: &str| {
            ProbeEvent::Message(Box::new(crate::im::channel::MessageEvent {
                event_id: format!("event-{id}"),
                chat: crate::im::channel::ChatRef {
                    id: "chat".into(),
                    thread_id: None,
                    kind: crate::im::channel::ChatKind::Dm,
                    title: None,
                },
                sender: crate::im::channel::Sender {
                    id: id.into(),
                    name: Some("Alice".into()),
                    is_bot: false,
                    dm_chat: None,
                },
                message_id: None,
                text: text.into(),
                attachments: Vec::new(),
                reply_to: None,
                mention: false,
                timestamp_ms: 0,
                chat_capabilities: None,
            }))
        };
        let setup_ui = app.im_setup.as_mut().expect("panel");
        apply_probe_event(
            setup_ui,
            ProbeEvent::Ready {
                instance: "tg-main".into(),
                account: None,
            },
        );
        apply_probe_event(setup_ui, message("7", "hello"));
        assert!(setup_ui.owners.is_empty());
        apply_probe_event(setup_ui, message("42", "/start 482913"));
        assert_eq!(setup_ui.owners.len(), 1);
        assert_eq!(setup_ui.owners[0].entry, "tg-main:42");
        let text = panel_text(&app, 120);
        assert!(text.contains("without the code"), "{text}");
        assert!(text.contains("tg-main:42"), "{text}");

        handle_key(&mut app, key(KeyCode::Enter));
        assert!(matches!(ui(&app).step, Step::Review { .. }));
        handle_key(&mut app, key(KeyCode::Down));
        assert_eq!(ui(&app).storage, SecretStorage::Environment);
    }

    #[test]
    fn pairing_needs_an_owner_unless_the_config_has_one() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut app = test_app(&directory);
        let setup_ui = app.im_setup.as_mut().expect("panel");
        setup_ui.choose(setup::platform("wecom").expect("wecom"));
        setup_ui.pairing = Some(Pairing {
            probe: None,
            code: "111111".to_owned(),
            instance: None,
            state: PairState::Stopped("no callback".to_owned()),
            log: Vec::new(),
            hint: None,
            ignored: Vec::new(),
            manual: None,
            manual_error: None,
        });
        setup_ui.step = Step::Pair;
        handle_key(&mut app, key(KeyCode::Enter));
        assert!(matches!(ui(&app).step, Step::Pair));
        assert!(panel_text(&app, 120).contains("Pair an owner first"));

        handle_key(&mut app, key(KeyCode::Char('m')));
        type_text(&mut app, "zhangsan");
        handle_key(&mut app, key(KeyCode::Enter));
        assert_eq!(ui(&app).owners[0].entry, "wecom:zhangsan");
        handle_key(&mut app, key(KeyCode::Enter));
        assert!(matches!(ui(&app).step, Step::Review { .. }));
    }

    #[test]
    fn only_owners_of_the_same_bot_skip_pairing() {
        let directory = tempfile::tempdir().expect("temporary directory");
        std::fs::write(
            directory.path().join("im.json"),
            r#"{"owners":["discord:7","telegram:42"],"channels":[{"name":"discord","adapter":"discord"}]}"#,
        )
        .expect("write");
        let mut app = test_app(&directory);
        let setup_ui = app.im_setup.as_mut().expect("panel");
        setup_ui.choose(setup::platform("telegram").expect("telegram"));
        assert_eq!(setup_ui.existing_owners(), ["telegram:42"]);
        assert_eq!(setup_ui.known_owners(), 1);
        setup_ui.choose(setup::platform("wecom").expect("wecom"));
        assert!(setup_ui.existing_owners().is_empty());
        assert_eq!(setup_ui.known_owners(), 0);
    }

    #[test]
    fn a_narrow_panel_uses_the_compact_progress_row() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let app = test_app(&directory);
        let text = panel_text(&app, 40);
        assert!(text.contains("Step 1 of 6 · Platform"), "{text}");
        let wide = panel_text(&app, 160);
        assert!(wide.contains("● Platform › Create bot"), "{wide}");
    }

    #[test]
    fn words_wrap_at_the_width() {
        assert_eq!(wrap_words("one two three", 7), ["one two", "three"]);
        assert_eq!(wrap_words("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(wrap_words("", 4), [""]);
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
                ignored: vec![payload.to_owned()],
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
        let mut app = App::new("openai", None, "gpt-4o", String::new(), None);
        open(&mut app, PathBuf::from("/tmp/im.toml"), None, None);
        {
            let ui = app.im_setup.as_mut().expect("panel");
            ui.choose(setup::platform("telegram").expect("telegram"));
            ui.step = Step::Credentials;
            ui.verified = Some(Verified {
                identity: "@old_bot".to_owned(),
                ..Verified::default()
            });
            ui.owners.push(PairedOwner {
                entry: "owner-1".to_owned(),
                name: None,
            });
        }
        assert!(handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)
        ));
        {
            let ui = app.im_setup.as_mut().expect("panel");
            assert!(ui.verified.is_none());
            assert!(ui.owners.is_empty());
            ui.verified = Some(Verified {
                identity: "@old_bot".to_owned(),
                ..Verified::default()
            });
            ui.owners.push(PairedOwner {
                entry: "owner-2".to_owned(),
                name: None,
            });
        }
        assert!(handle_paste(&mut app, "new-token"));
        let ui = app.im_setup.as_ref().expect("panel");
        assert!(ui.verified.is_none());
        assert!(ui.owners.is_empty());
    }
}
