//! Model, scoped-model, theme, permission, thinking, settings, warnings and trust pickers,
//! plus the picker mouse hit types and the settings rows.

use super::*;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ScopedModelOption {
    pub(crate) provider: String,
    pub(crate) model_id: String,
    pub(crate) name: String,
    pub(crate) label: Option<String>,
}

impl From<&vanora_core::runtime::ModelRecord> for ScopedModelOption {
    fn from(model: &vanora_core::runtime::ModelRecord) -> Self {
        Self {
            provider: model.provider.clone(),
            model_id: model.id.clone(),
            name: model.name.clone(),
            label: model.label().map(str::to_owned),
        }
    }
}

impl ScopedModelOption {
    pub(crate) fn key(&self) -> String {
        scoped_model_key(&self.provider, &self.model_id)
    }
}

/// The scoped-models editor's visible rows, pi's `maxVisible`; a page step moves by it.
pub(crate) const SCOPED_MODELS_VISIBLE: usize = 8;

pub(crate) struct ScopedModelsEditor {
    pub(crate) items: Vec<ScopedModelsEditorItem>,
    /// The position in the rows the editor's own search row keeps, not in `items`.
    pub(crate) selected: usize,
    pub(crate) enabled_ids: Option<Vec<String>>,
    pub(crate) dirty: bool,
}

pub(crate) struct ScopedModelsEditorItem {
    pub(crate) provider: String,
    pub(crate) model_id: String,
    pub(crate) key: String,
    pub(crate) name: String,
    pub(crate) label: Option<String>,
    pub(crate) current: bool,
}

pub(crate) struct ModelPicker {
    pub(crate) items: Vec<PromptAutocompleteItem>,
    pub(crate) query: LineEditor,
    /// The position in `items` of every row the picker shows, in display order. Rebuilt on open
    /// and whenever the query, scope or items change, never per frame.
    pub(crate) filtered: Vec<usize>,
    pub(crate) selected: usize,
    pub(crate) speed: Option<ModelSpeedPicker>,
}

pub(crate) struct ModelSpeedPicker {
    pub(crate) value: String,
    pub(crate) selected: usize,
    /// Opened on its own (from the status band's token speed) rather than after picking a
    /// model, so Esc closes the picker instead of stepping back to the model list.
    pub(crate) standalone: bool,
}

impl ModelPicker {
    /// Builds a picker whose rows are the items `query` and the scope keep, in display order.
    pub(crate) fn new(
        items: Vec<PromptAutocompleteItem>,
        query: LineEditor,
        selected: usize,
        scope: ModelScope,
        scoped_models: &[ScopedModel],
        current_model: Option<&str>,
        default_model: Option<&str>,
    ) -> Self {
        let filtered = filtered_model_picker_indices(
            &items,
            &query,
            scope,
            scoped_models,
            current_model,
            default_model,
        );
        Self {
            items,
            query,
            filtered,
            selected,
            speed: None,
        }
    }

    /// Rebuilds `filtered` after the query, scope or items changed.
    pub(crate) fn refilter(
        &mut self,
        scope: ModelScope,
        scoped_models: &[ScopedModel],
        current_model: Option<&str>,
        default_model: Option<&str>,
    ) {
        self.filtered = filtered_model_picker_indices(
            &self.items,
            &self.query,
            scope,
            scoped_models,
            current_model,
            default_model,
        );
    }

    pub(crate) fn edit_query(
        &mut self,
        scope: ModelScope,
        scoped_models: &[ScopedModel],
        current_model: Option<&str>,
        default_model: Option<&str>,
        edit: impl FnOnce(&mut LineEditor) -> bool,
    ) {
        if edit(&mut self.query) {
            self.refilter(scope, scoped_models, current_model, default_model);
            self.selected = 0;
        }
    }

    /// The item a `filtered` position shows.
    pub(crate) fn filtered_item(&self, position: usize) -> Option<&PromptAutocompleteItem> {
        self.filtered
            .get(position)
            .and_then(|index| self.items.get(*index))
    }

    /// The position of `value` in the rows the picker shows.
    pub(crate) fn filtered_position(&self, value: &str) -> Option<usize> {
        self.filtered
            .iter()
            .position(|index| self.items[*index].value == value)
    }

    pub(crate) fn focus_preferred_model(&mut self, app: &App) {
        self.selected = [
            app.default_model_value.as_deref(),
            app.current_model_value.as_deref(),
        ]
        .into_iter()
        .flatten()
        .find_map(|value| self.filtered_position(value))
        .unwrap_or(0);
    }
}

/// The model picker's list scope: every authenticated model, or only the session's scoped models.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum ModelScope {
    #[default]
    All,
    Scoped,
}

impl ModelScope {
    pub(crate) fn toggle(self) -> Self {
        match self {
            Self::All => Self::Scoped,
            Self::Scoped => Self::All,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Scoped => "scoped",
        }
    }
}

pub(crate) struct ThemePicker {
    pub(crate) items: Vec<String>,
    panel: vanora_tui_sdk::Panel,
}

impl ThemePicker {
    const LIST: &str = "themes";

    pub(crate) fn new(items: Vec<String>, selected: usize) -> Self {
        use vanora_tui_sdk::{ListItem, Panel, Widget};
        let rows = items
            .iter()
            .map(|name| ListItem::new(name.clone(), name.clone()))
            .collect();
        let panel = Panel::new(Widget::list(Self::LIST, rows, selected));
        Self { items, panel }
    }

    pub(crate) fn selection(&self) -> vanora_tui_sdk::ListSelection {
        self.panel
            .list_selection(Self::LIST)
            .expect("theme list is mounted")
    }

    pub(crate) fn select(&mut self, index: usize) -> bool {
        self.panel.select_list(Self::LIST, index)
    }

    pub(crate) fn move_selection(&mut self, code: KeyCode) {
        self.panel
            .dispatch(&Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    }
}

pub(crate) enum PermissionPickerTarget {
    Session(Option<mpsc::UnboundedSender<SessionSettingRequest>>),
    Default(PathBuf),
}

/// The session picker and the saved default share the same list of presets.
pub(crate) struct PermissionPresetPicker {
    pub(crate) selected: usize,
    pub(crate) target: PermissionPickerTarget,
}

impl PermissionPresetPicker {
    pub(crate) fn is_default(&self) -> bool {
        matches!(self.target, PermissionPickerTarget::Default(_))
    }

    pub(crate) fn len(&self) -> usize {
        // The last row of the defaults picker removes the saved preference.
        PermissionPreset::ALL.len() + usize::from(self.is_default())
    }
}

/// The picker label for one permission preset.
pub(crate) fn permission_preset_label(preset: PermissionPreset) -> &'static str {
    match preset {
        PermissionPreset::AskForApproval => "Ask for approval",
        PermissionPreset::ApproveForMe => "Approve for me",
        PermissionPreset::FullAccess => "Full access",
        PermissionPreset::ReadOnly => "Read only",
        PermissionPreset::Custom => "Custom",
    }
}

/// Convert the session's permission axes into the protocol payload the TUI
/// carries alongside the preset label.
pub(crate) fn permission_settings(
    axes: vanora_core::runtime::permissions::PermissionAxes,
) -> RpcPermissionSettings {
    RpcPermissionSettings {
        sandbox_mode: match axes.sandbox_mode {
            vanora_core::runtime::permissions::SandboxMode::ReadOnly => {
                vanora_core::protocol::SandboxMode::ReadOnly
            }
            vanora_core::runtime::permissions::SandboxMode::WorkspaceWrite => {
                vanora_core::protocol::SandboxMode::WorkspaceWrite
            }
            vanora_core::runtime::permissions::SandboxMode::DangerFullAccess => {
                vanora_core::protocol::SandboxMode::DangerFullAccess
            }
        },
        approval_policy: axes.approval.into(),
        auto_review: axes.auto_review,
    }
}

/// Human-readable axes shown under the `/permissions` picker.
pub(crate) fn permission_settings_description(settings: &RpcPermissionSettings) -> String {
    let sandbox = match settings.sandbox_mode {
        vanora_core::protocol::SandboxMode::ReadOnly => "read-only",
        vanora_core::protocol::SandboxMode::WorkspaceWrite => "workspace-write",
        vanora_core::protocol::SandboxMode::DangerFullAccess => "danger-full-access",
    };
    let approval =
        vanora_core::runtime::permissions::ApprovalPolicy::from(settings.approval_policy);
    let review = if settings.auto_review { "on" } else { "off" };
    format!("sandbox {sandbox} · approval {approval} · auto-review {review}")
}

/// The picker description for one permission preset.
pub(crate) fn permission_preset_description(preset: PermissionPreset) -> &'static str {
    match preset {
        PermissionPreset::AskForApproval => {
            "workspace writes allowed · ask before unconfined calls"
        }
        PermissionPreset::ApproveForMe => {
            "unconfined calls are reviewed automatically; uncertain calls ask"
        }
        PermissionPreset::FullAccess => "no sandbox · no prompts",
        PermissionPreset::ReadOnly => {
            "sandboxed writes blocked · other settings may allow external actions"
        }
        PermissionPreset::Custom => "sandbox and approval chosen independently",
    }
}

pub(crate) struct ThinkingPicker {
    pub(crate) items: Vec<PromptAutocompleteItem>,
    pub(crate) selected: usize,
}

/// The two-list `/settings` picker that edits per-model thinking overrides.
pub(crate) struct ModelThinkingPicker {
    /// The settings file the picker reads on open and writes on confirm.
    pub(crate) settings_path: PathBuf,
    /// The configured models, whose `value` is the `provider/model` settings key.
    pub(crate) models: Vec<PromptAutocompleteItem>,
    /// The overrides read when the picker opened and updated after each write.
    pub(crate) overrides: BTreeMap<String, ThinkingSelection>,
    pub(crate) stage: ModelThinkingStage,
    pub(crate) selected: usize,
}

/// The list [`ModelThinkingPicker`] is showing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ModelThinkingStage {
    Models,
    Levels { model: String },
}

/// The thinking levels the per-model override picker offers, in effort order.
pub(crate) const MODEL_THINKING_LEVEL_NAMES: [&str; 7] =
    ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// One row of the per-model thinking level list.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ModelThinkingLevelChoice {
    Level(ThinkingSelection),
    ClearOverride,
}

/// The level list for `model`: every level, then the clear row when an override exists.
pub(crate) fn model_thinking_level_choices(
    model: &str,
    overrides: &BTreeMap<String, ThinkingSelection>,
) -> Vec<ModelThinkingLevelChoice> {
    let mut choices = MODEL_THINKING_LEVEL_NAMES
        .iter()
        .filter_map(|name| parse_thinking_level_name(name))
        .map(ModelThinkingLevelChoice::Level)
        .collect::<Vec<_>>();
    if overrides.contains_key(model) {
        choices.push(ModelThinkingLevelChoice::ClearOverride);
    }
    choices
}

pub(crate) const SETTINGS_PAGE_SIZE: usize = 10;

pub(crate) struct SettingsPicker {
    pub(crate) items: Vec<SettingsRow>,
    pub(crate) query: LineEditor,
    /// Selection and mouse hits index the filtered list directly.
    pub(crate) filtered: Vec<SettingsRow>,
    pub(crate) selected: usize,
    pub(crate) contributions: Vec<tui_plugins::SettingsContribution>,
}

impl SettingsPicker {
    pub(crate) fn new(items: Vec<SettingsRow>, selected: usize) -> Self {
        Self {
            filtered: items.clone(),
            items,
            query: LineEditor::default(),
            selected,
            contributions: Vec::new(),
        }
    }

    pub(crate) fn set_contributions(
        &mut self,
        contributions: Vec<tui_plugins::SettingsContribution>,
    ) {
        self.items
            .retain(|row| !matches!(row, SettingsRow::Plugin(_)));
        self.items
            .extend((0..contributions.len()).map(SettingsRow::Plugin));
        self.contributions = contributions;
        self.refilter();
        self.selected = self.selected.min(self.filtered.len().saturating_sub(1));
    }

    pub(crate) fn label(&self, row: SettingsRow) -> &str {
        match row {
            SettingsRow::Plugin(index) => &self.contributions[index].label,
            _ => row.label(),
        }
    }

    pub(crate) fn edit_query(&mut self, edit: impl FnOnce(&mut LineEditor) -> bool) {
        if edit(&mut self.query) {
            self.selected = 0;
            self.refilter();
        }
    }

    fn refilter(&mut self) {
        self.filtered =
            settings_matches(&self.query, self.items.iter().map(|&row| self.label(row)))
                .into_iter()
                .map(|index| self.items[index])
                .collect();
    }
}

/// Each word must match the label, but the words can appear in any order.
pub(crate) fn settings_matches<'a>(
    query: &str,
    labels: impl Iterator<Item = &'a str>,
) -> Vec<usize> {
    let words = query
        .split(|ch: char| ch.is_whitespace() || ch == '/')
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    let mut matches = labels
        .enumerate()
        .filter_map(|(index, label)| {
            let score = words
                .iter()
                .map(|word| autocomplete_fuzzy_score(label, word))
                .sum::<Option<usize>>()?;
            Some((score, index))
        })
        .collect::<Vec<_>>();
    matches.sort_by_key(|&(score, _)| score);
    matches.into_iter().map(|(_, index)| index).collect()
}

pub(crate) fn settings_selection(
    key: KeyCode,
    selected: usize,
    len: usize,
    query_empty: bool,
) -> Option<usize> {
    let last = len.saturating_sub(1);
    match key {
        KeyCode::Up => Some(if selected == 0 { last } else { selected - 1 }),
        KeyCode::Down if len > 0 => Some((selected + 1) % len),
        KeyCode::Down => Some(0),
        KeyCode::PageUp => Some(selected.saturating_sub(SETTINGS_PAGE_SIZE)),
        KeyCode::PageDown => Some((selected + SETTINGS_PAGE_SIZE).min(last)),
        KeyCode::Home if query_empty => Some(0),
        KeyCode::End if query_empty => Some(last),
        _ => None,
    }
}

pub(crate) struct CompactionThresholdDraft {
    pub(crate) percent: Option<u8>,
}

impl CompactionThresholdDraft {
    pub(crate) fn adjust(&mut self, step: i16) {
        self.percent = Some(self.percent.map_or(85, |percent| {
            (i16::from(percent) + step).clamp(1, 100) as u8
        }));
    }
}

/// The `Warnings` submenu. It opens from the settings list and leaves it
/// underneath; Escape returns to the list.
pub(crate) struct WarningsPicker {
    pub(crate) settings_path: PathBuf,
    pub(crate) selected: usize,
}

/// One project plugin hash and whether the saved settings trust that exact hash.
pub(crate) struct TrustPlugin {
    pub(crate) name: String,
    pub(crate) hash: String,
    pub(crate) trusted: bool,
}

/// What the saved settings say about the whole project. Vanora trusts plugin
/// hashes rather than directory paths, so a project can be partly trusted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TrustSavedDecision {
    Trusted,
    Untrusted,
    Partial,
}

/// The project trust picker `/trust` opens. It lists the project's plugin hashes
/// and two options: trust every hash, or remove these plugins from the saved
/// trust map. A saved decision only reaches later sessions; the current session
/// line is the full-hash judgment taken when the picker opened.
pub(crate) struct TrustPicker {
    pub(crate) workspace: PathBuf,
    pub(crate) plugins: Vec<TrustPlugin>,
    pub(crate) signatures: BTreeMap<String, vanora_core::protocol::PluginSignatureStatus>,
    /// Whether every project hash was trusted when the picker opened.
    pub(crate) session_trusted: bool,
    /// The selected option: `0` trusts every hash, `1` removes them from the
    /// saved trust map.
    pub(crate) selected: usize,
}

/// The two rows the trust picker saves.
pub(crate) const TRUST_PICKER_OPTIONS: [&str; 2] =
    ["Trust verified plugins", "Revoke project plugin trust"];

impl TrustPicker {
    pub(crate) fn new(
        workspace: PathBuf,
        plugins: Vec<(String, String)>,
        trusted: &BTreeMap<String, String>,
    ) -> Self {
        let plugins = plugins
            .into_iter()
            .map(|(name, hash)| {
                let trusted = trusted.get(&name) == Some(&hash);
                TrustPlugin {
                    name,
                    hash,
                    trusted,
                }
            })
            .collect::<Vec<_>>();
        let session_trusted = plugins.iter().all(|plugin| plugin.trusted);
        let saved_decision = saved_decision(&plugins);
        let selected = usize::from(saved_decision == TrustSavedDecision::Untrusted);
        Self {
            workspace,
            plugins,
            signatures: BTreeMap::new(),
            session_trusted,
            selected,
        }
    }

    pub(crate) fn saved_decision(&self) -> TrustSavedDecision {
        saved_decision(&self.plugins)
    }

    /// Whether option `index` matches the saved project decision, so the picker
    /// marks it the way pi marks its saved path option.
    pub(crate) fn option_is_saved(&self, index: usize) -> bool {
        match self.saved_decision() {
            TrustSavedDecision::Trusted => index == 0,
            TrustSavedDecision::Untrusted => index == 1,
            TrustSavedDecision::Partial => false,
        }
    }

    /// Save the selected option and return the receipt for the status row.
    pub(crate) fn save(&self, settings_path: &Path) -> Result<String> {
        let update = self.update();
        let count = vanora_core::runtime::plugins::update_project_plugin_trust(
            &self.workspace,
            settings_path,
            &update.reviewed,
            update.trusted,
        )?;
        let label = if update.trusted {
            "Trusted"
        } else {
            "Untrusted"
        };
        Ok(format!(
            "{label} {count} project plugin(s) for future sessions"
        ))
    }

    pub(crate) fn update(&self) -> vanora_core::protocol::ProjectPluginTrustUpdate {
        vanora_core::protocol::ProjectPluginTrustUpdate {
            workspace: self.workspace.to_string_lossy().into_owned(),
            reviewed: self
                .plugins
                .iter()
                .map(|plugin| (plugin.name.clone(), plugin.hash.clone()))
                .collect(),
            trusted: self.selected == 0,
        }
    }
}

/// The project decision saved in `trustedPlugins`: all hashes match, none
/// match, or only some do.
pub(crate) fn saved_decision(plugins: &[TrustPlugin]) -> TrustSavedDecision {
    let trusted = plugins.iter().filter(|plugin| plugin.trusted).count();
    if trusted == 0 {
        TrustSavedDecision::Untrusted
    } else if trusted == plugins.len() {
        TrustSavedDecision::Trusted
    } else {
        TrustSavedDecision::Partial
    }
}

/// The docked picker a mouse row belongs to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PickerMouseTarget {
    Hosts,
    Remote,
    PairedDevices,
    RemoteAdvanced,
    RemoteInterfaces,
    Login,
    Thinking,
    Theme,
    Permissions,
    Mcp,
    Session,
    Tree,
    Fork,
    Settings,
    PluginSettings,
    Trust,
    Model,
    RoleModels,
    ScopedModels,
    SideQuestions,
    CompactConfirm,
    GoalConfirmation,
    BugReport,
    Warnings,
    ModelThinking,
    BranchSummary,
    /// The `/checkpoint` restore points, then the scope rows of the chosen one.
    Checkpoint,
}

/// What a press on a picker's already-selected row does, which is what its confirm key does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PickerMouseActivate {
    /// Activate a menu command on the first press.
    Immediate,
    /// Move focus to a field without submitting its form.
    FocusField,
    /// Apply the row and close: the model, session, theme and thinking pickers.
    Select,
    /// Open the entry the row stands for: the `/tree` and `/fork` lists.
    Confirm,
    /// Flip the row's value in place: `/settings` and the model scope editor.
    Toggle,
}

/// One selectable row of a docked picker: the item it selects and how a second press activates it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PickerMouseRow {
    pub(crate) target: PickerMouseTarget,
    /// The index `selected` takes, in the space the picker navigates: the filtered list for the
    /// model and session pickers, the picker's own list otherwise.
    pub(crate) item: usize,
    pub(crate) activate: PickerMouseActivate,
}

/// The screen rows a picker panel covers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PickerMousePanel {
    /// The first screen row of the panel, its first row.
    pub(crate) first: u16,
    /// The last screen row of the panel, its last row.
    pub(crate) last: u16,
    pub(crate) target: PickerMouseTarget,
}

/// The picker rows a mouse event in the dock can hit, in screen rows.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct PickerMouseHits {
    /// The panel of every shown picker: a wheel over one moves that picker's selection instead of
    /// scrolling the transcript.
    pub(crate) panels: Vec<PickerMousePanel>,
    /// The selectable rows, in screen order.
    pub(crate) items: Vec<(u16, PickerMouseRow)>,
    /// The scroll bounds of the currently painted sign-in details.
    pub(crate) login_scroll: Option<crate::login::LoginScroll>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SettingsRow {
    Model,
    ThinkingLevel,
    Theme,
    TuiMode,
    FrameMargins,
    FullscreenExitOutput,
    DefaultProjectTrust,
    DefaultPermissions,
    AutoCompaction,
    CompactionThreshold,
    AutoRetry,
    TaskCompletionNotifications,
    SteeringMode,
    FollowUpMode,
    Transport,
    HttpIdleTimeout,
    EditorPadding,
    OutputPadding,
    AutocompleteMaxVisible,
    ClearOnShrink,
    HideThinking,
    NoticeCacheMisses,
    NoticeCacheWarming,
    NoticeCompactionCosts,
    NoticeReasoningDrops,
    ShowTips,
    QuietStartup,
    InstallTelemetry,
    DoubleEscape,
    TreeFilter,
    Warnings,
    SkillCommands,
    ShowImages,
    ImageWidth,
    AutoResizeImages,
    BlockImages,
    HardwareCursor,
    TerminalProgress,
    Scrollbar,
    CopyBehavior,
    WheelScroll,
    Mermaid,
    ModelThinking,
    CodeIndent,
    Plugin(usize),
}

impl SettingsRow {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Model => "Model",
            Self::ThinkingLevel => "Thinking level",
            Self::Theme => "Theme",
            Self::TuiMode => "TUI mode",
            Self::FrameMargins => "TUI margins",
            Self::FullscreenExitOutput => "Fullscreen exit output",
            Self::DefaultProjectTrust => "Default project trust",
            Self::DefaultPermissions => "Default permissions",
            Self::AutoCompaction => "Auto-compact",
            Self::CompactionThreshold => "Auto-compact threshold",
            Self::AutoRetry => "Auto-retry",
            Self::TaskCompletionNotifications => "Task completion notifications",
            Self::SteeringMode => "Steering batch size",
            Self::FollowUpMode => "Follow-up batch size",
            Self::Transport => "Transport",
            Self::HttpIdleTimeout => "HTTP idle timeout",
            Self::EditorPadding => "Editor padding",
            Self::OutputPadding => "Output padding",
            Self::AutocompleteMaxVisible => "Autocomplete max items",
            Self::ClearOnShrink => "Clear on shrink",
            Self::HideThinking => "Hide thinking",
            Self::NoticeCacheMisses => "Cache miss notices",
            Self::NoticeCacheWarming => "Cache warming notices",
            Self::NoticeCompactionCosts => "Compaction cost notices",
            Self::NoticeReasoningDrops => "Dropped reasoning notices",
            Self::ShowTips => "Show tips",
            Self::QuietStartup => "Quiet startup",
            Self::InstallTelemetry => "Install telemetry",
            Self::DoubleEscape => "Double-escape action",
            Self::TreeFilter => "Tree filter mode",
            Self::Warnings => "Warnings",
            Self::SkillCommands => "Skill commands",
            Self::ShowImages => "Show images",
            Self::ImageWidth => "Image width",
            Self::AutoResizeImages => "Auto-resize images",
            Self::BlockImages => "Block images",
            Self::HardwareCursor => "Show hardware cursor",
            Self::TerminalProgress => "Terminal progress",
            Self::Scrollbar => "Fullscreen scrollbar",
            Self::CopyBehavior => "Copy behavior",
            Self::WheelScroll => "Wheel scroll lines",
            Self::Mermaid => "Mermaid diagrams",
            Self::ModelThinking => "Default thinking level per model",
            Self::CodeIndent => "Code block indent",
            Self::Plugin(_) => "",
        }
    }

    pub(crate) fn description(self) -> &'static str {
        match self {
            Self::Model => "Select the model for this session",
            Self::ThinkingLevel => "Reasoning effort for the current model",
            Self::Theme => "Color theme for the interface",
            Self::TuiMode => {
                "Paint in the main screen so finished frames stay in scrollback, or fullscreen; restart to apply"
            }
            Self::FrameMargins => "Set the outer margin in terminal cells on each edge",
            Self::FullscreenExitOutput => {
                "Fullscreen exit prints the Vanora banner with the resume command, the transcript, or only the resume hint"
            }
            Self::DefaultProjectTrust => {
                "Project plugin trust at startup: ask, always trust, or never load project plugins"
            }
            Self::DefaultPermissions => {
                "Choose permissions for new local sessions. Use /permissions to change this session."
            }
            Self::AutoCompaction => "Automatically compact context when it gets too large",
            Self::CompactionThreshold => "Context usage that triggers automatic compaction",
            Self::AutoRetry => "Automatically retry transient provider errors",
            Self::TaskCompletionNotifications => {
                "Notify when a task settles: always, in the background, or never"
            }
            Self::SteeringMode => {
                "Apply one steering message at a time or all pending steering messages together"
            }
            Self::FollowUpMode => "Send one follow-up at a time or all pending follow-ups together",
            Self::Transport => "Preferred transport for providers that support multiple transports",
            Self::HttpIdleTimeout => {
                "Maximum idle gap while waiting for HTTP headers or body chunks. Disable for local models that pause longer than five minutes."
            }
            Self::EditorPadding => "Horizontal padding for input editor (0-3)",
            Self::OutputPadding => {
                "Horizontal padding for messages, tool output, and command output"
            }
            Self::AutocompleteMaxVisible => "Max visible items in autocomplete dropdown (3-20)",
            Self::ClearOnShrink => "Clear empty rows when content shrinks (may cause flicker)",
            Self::HideThinking => {
                "Start with thinking blocks hidden; the thinking toggle flips them"
            }
            Self::NoticeCacheMisses => {
                "Show transcript notices when prompt cache hits drop sharply"
            }
            Self::NoticeCacheWarming => {
                "Show transcript notices when a turn warms the prompt cache"
            }
            Self::NoticeCompactionCosts => {
                "Show transcript notices reporting token usage and cost for compactions"
            }
            Self::NoticeReasoningDrops => {
                "Show transcript notices for withheld or dropped provider reasoning diagnostics"
            }
            Self::ShowTips => {
                "Show rotating usage tips beneath the working indicator while a turn runs"
            }
            Self::QuietStartup => "Hide the startup logo, key hints, and onboarding rows",
            Self::InstallTelemetry => {
                "Send an anonymous version/update ping after changelog-detected updates"
            }
            Self::DoubleEscape => {
                "Action for pressing Escape twice in an empty editor: none, tree, or fork"
            }
            Self::TreeFilter => {
                "Initial session tree filter: default, no-tools, user-only, labeled-only, or all"
            }
            Self::Warnings => "Enable or disable individual warnings",
            Self::SkillCommands => "List /skill:* commands in prompt autocomplete",
            Self::ShowImages => "Render image previews in tool output and messages",
            Self::ImageWidth => "Thumbnail width for image previews in terminal cells (1-200)",
            Self::AutoResizeImages => "Resize images to the model's limits before sending them",
            Self::BlockImages => "Reject clipboard images and hide image previews",
            Self::HardwareCursor => "Keep the terminal cursor visible while the TUI runs",
            Self::TerminalProgress => {
                "Show the terminal's progress indicator while the agent works"
            }
            Self::Scrollbar => {
                "Fullscreen transcript scrollbar: auto shows it briefly after scrolling, always, or hidden"
            }
            Self::CopyBehavior => {
                "Mouse selection copy: on select copies it on release, explicit waits for a right click or the copy key"
            }
            Self::WheelScroll => {
                "Transcript rows per mouse wheel notch: auto, or a value from 1 to 100"
            }
            Self::Mermaid => {
                "Render supported mermaid fences as diagrams, or keep them as code blocks"
            }
            Self::ModelThinking => {
                "Override the default thinking level for specific models; Shift+Tab cycles in-session"
            }
            Self::CodeIndent => "Indentation in front of fenced code lines",
            Self::Plugin(_) => "",
        }
    }

    /// The description with the app's current keybindings, for rows whose copy names a key.
    pub(crate) fn description_for(self, app: &App) -> Cow<'static, str> {
        match self {
            Self::ModelThinking => Cow::Owned(format!(
                "Override the default thinking level for specific models. {} cycles in-session.",
                app.keymap.current().display_keys(keymap::THINKING_CYCLE)
            )),
            _ => Cow::Borrowed(self.description()),
        }
    }
}

/// Pi's five HTTP idle timeout choices, in picker order; zero disables it.
const HTTP_IDLE_TIMEOUT_CHOICES: [u64; 5] = [30_000, 60_000, 120_000, 300_000, 0];

/// The next HTTP idle timeout choice after `timeout_ms`.
pub(crate) fn next_http_idle_timeout(timeout_ms: u64) -> u64 {
    match HTTP_IDLE_TIMEOUT_CHOICES
        .iter()
        .position(|choice| *choice == timeout_ms)
    {
        Some(index) => HTTP_IDLE_TIMEOUT_CHOICES[(index + 1) % HTTP_IDLE_TIMEOUT_CHOICES.len()],
        None => HTTP_IDLE_TIMEOUT_CHOICES[0],
    }
}
