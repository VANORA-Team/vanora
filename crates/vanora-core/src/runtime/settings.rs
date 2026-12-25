//! User and project defaults for Vanora sessions.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::{self, File},
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::runtime::{
    ActionReviewSettings, CodeModeMode, PreferredTransport, ProviderRequestOptions, QueueMode,
    SessionDefaults, SessionStore, TaskCompletionNotificationMode, ThinkingLevel,
    ThinkingSelection,
    subagents::{SubagentModelSource, SubagentModels, SubagentRoleModel},
};

pub(crate) const MAX_SETTINGS_BYTES: u64 = 1024 * 1024;
const SETTINGS_BOM: &str = "\u{feff}";
/// Pi's default HTTP header or body idle timeout.
pub const DEFAULT_HTTP_IDLE_TIMEOUT_MS: u64 = 300_000;

/// Resolve a deployment-owned positive limit from an environment lookup.
///
/// Deployments set these variables to fit guards and timeouts to their own
/// hosts without rebuilding Vanora. The compiled value stays in effect when
/// the variable is unset, empty, malformed, or zero: zero would otherwise
/// disable a size guard or turn a timeout into an immediate failure.
pub fn environment_limit_from(
    lookup: impl Fn(&str) -> Option<String>,
    key: &str,
    default: u64,
) -> u64 {
    lookup(key)
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(default)
}

/// Provider HTTP retry and timeout overrides from `retry.provider`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ProviderRetrySettings {
    /// Maximum retry attempts after the initial provider request.
    pub max_retries: Option<u32>,
    /// Maximum server-requested retry delay in milliseconds; zero disables the cap.
    pub max_retry_delay_ms: Option<u64>,
    /// Time to wait until a provider starts to answer, in milliseconds.
    pub timeout_ms: Option<u64>,
}

impl ProviderRetrySettings {
    fn merge(&mut self, next: Self) {
        self.max_retries = next.max_retries.or(self.max_retries);
        self.max_retry_delay_ms = next.max_retry_delay_ms.or(self.max_retry_delay_ms);
        self.timeout_ms = next.timeout_ms.or(self.timeout_ms);
    }
}

/// Per-model compaction token overrides from `compaction.modelOverrides`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CompactionModelOverride {
    pub reserve_tokens: Option<u64>,
    pub keep_recent_tokens: Option<u64>,
}

impl CompactionModelOverride {
    fn merge(&mut self, next: Self) {
        self.reserve_tokens = next.reserve_tokens.or(self.reserve_tokens);
        self.keep_recent_tokens = next.keep_recent_tokens.or(self.keep_recent_tokens);
    }
}

/// Defaults loaded from Vanora's user and project settings files.
#[derive(Clone, Debug)]
pub struct VanoraSettings {
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    pub default_thinking_level: Option<ThinkingSelection>,
    /// Whether `defaultThinkingLevel` was explicitly configured in settings
    /// files (rather than using the built-in `medium` fallback).
    pub default_thinking_level_explicit: bool,
    /// Per-model thinking levels from `modelThinkingLevels`, keyed by
    /// `provider/modelId`.
    pub model_thinking_levels: BTreeMap<String, ThinkingSelection>,
    /// Custom session storage directory from `sessionDir`. The directory
    /// directly contains session JSONL files.
    pub session_dir: Option<PathBuf>,
    /// Per-model compaction token overrides from `compaction.modelOverrides`.
    pub compaction_model_overrides: BTreeMap<String, CompactionModelOverride>,
    /// Optional trigger as a percentage of the active model's context window.
    pub compaction_trigger_percent: Option<u8>,
    /// Whether this threshold comes from a trusted project's settings file.
    pub compaction_trigger_percent_from_project: bool,
    /// Model patterns for cycling, in the same format as `--models`.
    /// `None` leaves every authenticated model in the cycle.
    pub enabled_models: Option<Vec<String>>,
    /// Additional skill files or directories from Pi's `skills` settings array.
    pub skills: Option<Vec<String>>,
    /// Additional prompt template files or directories from Pi's `prompts`
    /// settings array.
    pub prompts: Option<Vec<String>>,
    /// Additional plugin directories from the `plugins` settings array.
    pub plugins: Option<Vec<String>>,
    /// Whether the effective plugin directories came from project settings.
    pub plugins_from_project: bool,
    /// Subagent role model overrides from `subagents`.
    pub subagents: SubagentModels,
    /// Report completed background subagent runs as parent queue input.
    pub subagent_notify_parent: bool,
    /// How finished and stuck subagents are followed up, from `subagents`.
    pub subagent_lifecycle: crate::runtime::SubagentLifecycle,
    /// Project plugin trust hashes keyed by plugin name.
    pub trusted_plugins: BTreeMap<String, String>,
    /// The user's `defaultProjectTrust: "always"`: treat project plugins as
    /// trusted without recording their hashes. Only user settings set it, so a
    /// project cannot trust its own plugins.
    pub trust_project_plugins: bool,
    pub session_defaults: SessionDefaults,
    pub provider_retry: ProviderRetrySettings,
    /// When to report a settled task through the desktop notification adapter.
    pub task_completion_notification_mode: TaskCompletionNotificationMode,
    /// Whether Core tells the account's other devices that a session waits for
    /// the user (`notifications.inputRequest`). Only `off` stops the reports.
    pub input_request_notification_mode: TaskCompletionNotificationMode,
    /// Process-wide CodeMode worker limit from the user's `codemode.workers`,
    /// bounded to 1..=16. `VANORA_CODEMODE_WORKERS` supplies the default when
    /// unset.
    pub codemode_workers: Option<usize>,
    /// Process-wide Workflow worker limit from the user's `workflow.workers`,
    /// bounded to 1..=16. `VANORA_WORKFLOW_WORKERS` supplies the default when
    /// unset.
    pub workflow_workers: Option<usize>,
    /// Expose the full built-in tool catalog in every request.
    pub full_tool_catalog: bool,
    /// Whether the built-in search tool may submit queries to external services.
    pub web_search_enabled: bool,
    /// User-controlled review of proposed tool actions.
    pub action_review: ActionReviewSettings,
    /// HTTP header or body idle timeout in milliseconds from `httpIdleTimeoutMs`.
    /// Zero disables the timeout.
    pub http_idle_timeout_ms: u64,
    /// Preferred provider transport from `transport` for APIs supporting more
    /// than one, such as OpenAI Codex WebSocket and SSE.
    pub preferred_transport: PreferredTransport,
    /// Whether provider requests attribute Vanora as a CLI agent, from
    /// `enableInstallTelemetry`. `VANORA_TELEMETRY` overrides the stored value
    /// when [`Self::install_telemetry_enabled`] resolves it.
    pub enable_install_telemetry: bool,
    /// Whether `warnings.anthropicExtraUsage` warns when an Anthropic subscription
    /// credential may draw from paid extra usage.
    pub anthropic_extra_usage_warning: bool,
    /// `branchSummary.skipPrompt`: jump in the session tree without asking whether to
    /// summarize the abandoned branch.
    pub branch_summary_skip_prompt: bool,
    /// Upper bound for a goal's `token_budget`, from `maxGoalTokenBudget`.
    pub max_goal_token_budget: Option<u64>,
}

impl Default for VanoraSettings {
    fn default() -> Self {
        Self {
            default_provider: None,
            default_model: None,
            default_thinking_level: Some(ThinkingSelection::Level(ThinkingLevel::Medium)),
            default_thinking_level_explicit: false,
            model_thinking_levels: BTreeMap::new(),
            session_dir: None,
            compaction_model_overrides: BTreeMap::new(),
            compaction_trigger_percent: None,
            compaction_trigger_percent_from_project: false,
            enabled_models: None,
            skills: None,
            prompts: None,
            plugins: None,
            plugins_from_project: false,
            trusted_plugins: BTreeMap::new(),
            trust_project_plugins: false,
            session_defaults: SessionDefaults::default(),
            provider_retry: ProviderRetrySettings::default(),
            task_completion_notification_mode: TaskCompletionNotificationMode::default(),
            input_request_notification_mode: TaskCompletionNotificationMode::default(),
            subagents: SubagentModels::default(),
            subagent_notify_parent: false,
            subagent_lifecycle: crate::runtime::SubagentLifecycle::default(),
            codemode_workers: None,
            workflow_workers: None,
            full_tool_catalog: false,
            web_search_enabled: true,
            action_review: ActionReviewSettings::default(),
            http_idle_timeout_ms: DEFAULT_HTTP_IDLE_TIMEOUT_MS,
            preferred_transport: PreferredTransport::Auto,
            enable_install_telemetry: true,
            anthropic_extra_usage_warning: true,
            branch_summary_skip_prompt: false,
            max_goal_token_budget: None,
        }
    }
}

impl VanoraSettings {
    /// Read one setting value for plugin actions.
    pub fn value_for_key(&self, key: &str) -> serde_json::Value {
        match key {
            "defaultProvider" => json_value(&self.default_provider),
            "defaultModel" => json_value(&self.default_model),
            "defaultThinkingLevel" => json_value(
                &self
                    .default_thinking_level
                    .and_then(crate::runtime::model_selection::thinking_selection_level_name),
            ),
            "enabledModels" => json_value(&self.enabled_models),
            "webSearch.enabled" => json_value(&self.web_search_enabled),
            "skills" => json_value(&self.skills),
            "prompts" => json_value(&self.prompts),
            "plugins" => json_value(&self.plugins),
            "sessionDir" => json_value(
                &self
                    .session_dir
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned()),
            ),
            "trustedPlugins" => json_value(&self.trusted_plugins),
            _ => serde_json::Value::Null,
        }
    }

    /// Resolve configured skill paths for discovery.
    pub fn skill_paths(&self) -> Vec<PathBuf> {
        self.skills
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(PathBuf::from)
            .collect()
    }

    /// Resolve configured prompt-template paths for discovery.
    pub fn prompt_paths(&self) -> Vec<PathBuf> {
        self.prompts
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(PathBuf::from)
            .collect()
    }

    /// Load user settings followed by project settings, with project values
    /// overriding individual user values. Missing or invalid values inherit
    /// the previous layer.
    pub fn load(workspace: &Path, user_config_dir: &Path) -> Self {
        let settings = Self::read_for_workspace(workspace, user_config_dir);
        crate::runtime::provider::configure_http_idle_timeout(settings.http_idle_timeout_ms);
        settings.apply_worker_limits();
        settings
    }

    /// Read layered project and user settings without changing process-wide runtime settings.
    pub fn read_for_workspace(workspace: &Path, user_config_dir: &Path) -> Self {
        let mut settings = Self::read_for_user(user_config_dir);
        settings.load_layer(&workspace.join(".vanora/settings.json"), Some(workspace));
        settings
    }

    /// Read only user settings without changing process-wide runtime settings.
    pub fn read_for_user(user_config_dir: &Path) -> Self {
        let mut settings = Self::default();
        settings.load_layer(&user_config_dir.join("settings.json"), None);
        settings
    }

    /// Apply runtime defaults from the user file while ignoring project settings.
    pub fn load_user(user_config_dir: &Path) -> Self {
        let settings = Self::read_for_user(user_config_dir);
        crate::runtime::provider::configure_http_idle_timeout(settings.http_idle_timeout_ms);
        settings.apply_worker_limits();
        settings
    }

    /// Apply the user's script worker limits to this process.
    pub(crate) fn apply_worker_limits(&self) {
        if let Some(workers) = self.codemode_workers {
            crate::runtime::codemode::set_codemode_worker_limit(workers);
        }
        if let Some(workers) = self.workflow_workers {
            crate::runtime::workflow::set_workflow_worker_limit(workers);
        }
    }

    pub(crate) fn project_plugin_paths(workspace: &Path) -> Vec<String> {
        let mut settings = Self::default();
        settings.load_layer(&workspace.join(".vanora/settings.json"), Some(workspace));
        settings.plugins.unwrap_or_default()
    }

    /// Resolve the thinking selection for a model. Precedence:
    /// 1. Per-model `modelThinkingLevels` entry in settings
    /// 2. Explicit global `defaultThinkingLevel` in settings
    /// 3. Model's own catalog / `models.json` / `/codex/models` default
    /// 4. Built-in fallback (`medium`)
    pub fn default_thinking_selection_for_model(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> Option<ThinkingSelection> {
        if let Some(level) = self
            .model_thinking_levels
            .get(&model_key(provider_id, model_id))
            .copied()
        {
            return Some(level);
        }
        if self.default_thinking_level_explicit {
            return self.default_thinking_level;
        }
        let mut record =
            crate::runtime::model_selection::model_record_for_identity(provider_id, model_id)
                .ok()
                .flatten();
        if provider_id == "openai-codex"
            && let Some(model) = record.as_mut()
        {
            crate::runtime::provider::codex_tiers::apply(std::slice::from_mut(model), None, None);
        }
        self.default_thinking_selection_for_model_record(provider_id, model_id, record.as_ref())
    }

    /// Resolve the thinking selection for a model when the caller already has
    /// its [`crate::runtime::ModelRecord`].
    pub fn default_thinking_selection_for_model_record(
        &self,
        provider_id: &str,
        model_id: &str,
        model: Option<&crate::runtime::ModelRecord>,
    ) -> Option<ThinkingSelection> {
        if let Some(level) = self
            .model_thinking_levels
            .get(&model_key(provider_id, model_id))
            .copied()
        {
            return Some(level);
        }
        if self.default_thinking_level_explicit {
            return self.default_thinking_level;
        }
        model
            .and_then(crate::runtime::ModelRecord::declared_default_thinking_selection)
            .or(self.default_thinking_level)
    }

    /// Resolve compaction token limits for a model. A matching
    /// `compaction.modelOverrides` entry takes precedence over the global
    /// `compaction.reserveTokens` and `compaction.keepRecentTokens` values.
    pub fn compaction_tokens_for_model(&self, provider_id: &str, model_id: &str) -> (u64, u64) {
        let override_tokens = self
            .compaction_model_overrides
            .get(&model_key(provider_id, model_id));
        (
            override_tokens
                .and_then(|entry| entry.reserve_tokens)
                .unwrap_or(self.session_defaults.compaction_reserve_tokens),
            override_tokens
                .and_then(|entry| entry.keep_recent_tokens)
                .unwrap_or(self.session_defaults.compaction_keep_recent_tokens),
        )
    }

    /// Capture runtime defaults for a newly created session using the
    /// selected model's compaction overrides.
    pub fn session_defaults_for_model(&self, provider_id: &str, model_id: &str) -> SessionDefaults {
        let (reserve_tokens, keep_recent_tokens) =
            self.compaction_tokens_for_model(provider_id, model_id);
        SessionDefaults {
            compaction_reserve_tokens: reserve_tokens,
            compaction_keep_recent_tokens: keep_recent_tokens,
            ..self.session_defaults
        }
    }

    /// Open the configured session store. `sessionDir` is used directly as the
    /// directory containing session JSONL files; without it the user-wide
    /// `~/.vanora/sessions/` store is used.
    pub fn session_store(&self) -> Result<SessionStore> {
        let current_dir = std::env::current_dir()
            .context("resolve the working directory for the sessionDir setting")?;
        self.session_store_from(&current_dir)
    }

    /// Testable form of [`Self::session_store`] with an explicit base directory
    /// for relative `sessionDir` paths.
    pub fn session_store_from(&self, working_directory: &Path) -> Result<SessionStore> {
        let store = match self.session_dir.as_deref() {
            Some(directory) => Ok(SessionStore::from_sessions_dir(resolve_session_dir(
                directory,
                working_directory,
            )?)),
            None => SessionStore::user().context("locate ~/.vanora/sessions"),
        }?;
        super::storage::migration::migrate_session_store_if_needed(&store)?;
        Ok(store)
    }

    /// Read the project-specific store for a workspace the caller has trusted.
    pub fn project_session_store(workspace: &Path) -> Result<Option<SessionStore>> {
        let path = workspace.join(".vanora/settings.json");
        let Some(fields) = read_settings(&path, Some(workspace))? else {
            return Ok(None);
        };
        read_nonempty_string(&path, &fields, "sessionDir")
            .map(|directory| {
                let directory = resolve_session_dir(Path::new(&directory), workspace)?;
                let store = SessionStore::from_sessions_dir(directory);
                super::storage::migration::migrate_session_store_if_needed(&store)?;
                Ok(store)
            })
            .transpose()
    }

    /// Resolve whether install telemetry is on. `VANORA_TELEMETRY` overrides the
    /// stored `enableInstallTelemetry` value; an unrecognized value is ignored.
    pub fn install_telemetry_enabled(&self) -> bool {
        let telemetry_env = std::env::var("VANORA_TELEMETRY").ok();
        resolve_install_telemetry(self.enable_install_telemetry, telemetry_env.as_deref())
    }

    /// Apply configured provider HTTP retry, timeout, and transport values to
    /// request options.
    ///
    /// Values absent from settings leave `options` unchanged so adapters keep
    /// their own defaults. The transport is always set, including an explicit
    /// `auto` that matches Pi's default. Install telemetry always applies, so a
    /// refused attribution is removed from an inherited identity.
    pub fn apply_provider_retry_options(&self, options: &mut ProviderRequestOptions) {
        if let Some(max_retries) = self.provider_retry.max_retries {
            options.max_retries = Some(max_retries);
        }
        if let Some(max_retry_delay_ms) = self.provider_retry.max_retry_delay_ms {
            options.max_retry_delay_ms = Some(max_retry_delay_ms);
        }
        if let Some(timeout_ms) = self.provider_retry.timeout_ms {
            options.timeout_ms = Some(timeout_ms);
        }
        options.transport = Some(self.preferred_transport);
        crate::runtime::provider::request::apply_install_telemetry_attribution(
            &mut options.identity,
            self.install_telemetry_enabled(),
        );
    }

    fn load_subagent_models(&mut self, path: &Path, value: &Value, project: bool) {
        let Some(object) = value.as_object() else {
            log::warn!(
                "vanora: invalid setting subagents in {}. Expected an object.",
                path.display()
            );
            return;
        };
        let source = if project {
            SubagentModelSource::Project
        } else {
            SubagentModelSource::User
        };
        if let Some(model) = object.get("model") {
            match model
                .as_str()
                .map(str::trim)
                .filter(|model| !model.is_empty())
            {
                Some(model) => {
                    self.subagents.model = Some(SubagentRoleModel {
                        model: model.to_owned(),
                        source,
                    });
                }
                None => log::warn!(
                    "vanora: invalid setting subagents.model in {}. Expected a non-empty string.",
                    path.display()
                ),
            }
        }
        if let Some(value) = object.get("notifyParent") {
            match value.as_bool() {
                Some(value) => self.subagent_notify_parent = value,
                None => log::warn!(
                    "vanora: invalid setting subagents.notifyParent in {}. Expected a boolean.",
                    path.display()
                ),
            }
        }
        if let Some(value) = object.get("promptIntegration") {
            match value.as_bool() {
                Some(value) => self.subagent_lifecycle.prompt_integration = value,
                None => log::warn!(
                    "vanora: invalid setting subagents.promptIntegration in {}. Expected a boolean.",
                    path.display()
                ),
            }
        }
        if let Some(value) = object.get("stallNoticeMinutes") {
            match value.as_u64() {
                Some(value) => self.subagent_lifecycle.stall_notice_minutes = value,
                None => log::warn!(
                    "vanora: invalid setting subagents.stallNoticeMinutes in {}. Expected a whole number of minutes, or 0 to disable the notice.",
                    path.display()
                ),
            }
        }
        if let Some(value) = object.get("retentionDays") {
            match value.as_u64().filter(|days| *days > 0) {
                // The cleanup covers the worktrees of every repository, so one
                // project does not decide how long the others keep theirs.
                Some(_) if project => log::warn!(
                    "vanora: ignoring setting subagents.retentionDays in {}. Set it in the user settings.",
                    path.display()
                ),
                Some(value) => self.subagent_lifecycle.retention_days = value,
                None => log::warn!(
                    "vanora: invalid setting subagents.retentionDays in {}. Expected a positive number of days.",
                    path.display()
                ),
            }
        }
        if let Some(roles) = object.get("roles") {
            let Some(roles) = roles.as_object() else {
                log::warn!(
                    "vanora: invalid setting subagents.roles in {}. Expected an object.",
                    path.display()
                );
                return;
            };
            for (role, value) in roles {
                let Some(object) = value.as_object() else {
                    log::warn!(
                        "vanora: invalid setting subagents.roles[{role}] in {}. Expected an object.",
                        path.display()
                    );
                    continue;
                };
                let Some(value) = object.get("model") else {
                    continue;
                };
                match value
                    .as_str()
                    .map(str::trim)
                    .filter(|model| !model.is_empty())
                {
                    Some(model) => {
                        self.subagents.roles.insert(
                            role.clone(),
                            SubagentRoleModel {
                                model: model.to_owned(),
                                source,
                            },
                        );
                    }
                    None => log::warn!(
                        "vanora: invalid setting subagents.roles[{role}].model in {}. Expected a non-empty string.",
                        path.display()
                    ),
                }
            }
        }
    }

    fn load_layer(&mut self, path: &Path, workspace: Option<&Path>) {
        let fields = match read_settings(path, workspace) {
            Ok(Some(fields)) => fields,
            Ok(None) => return,
            Err(error) => {
                log::warn!(
                    "vanora: could not load settings from {}: {error:#}",
                    path.display()
                );
                return;
            }
        };
        if let Some(provider) = read_nonempty_string(path, &fields, "defaultProvider") {
            self.default_provider = Some(provider);
        }
        if let Some(model) = read_nonempty_string(path, &fields, "defaultModel") {
            self.default_model = Some(model);
        }
        if let Some(level) = read_setting(
            path,
            "defaultThinkingLevel",
            fields.get("defaultThinkingLevel"),
            "off, minimal, low, medium, high, xhigh, max, or persistent",
            read_thinking_level,
        ) {
            self.default_thinking_level = Some(level);
            self.default_thinking_level_explicit = true;
        }
        if let Some(levels) = fields.get("modelThinkingLevels") {
            match levels.as_object() {
                Some(levels) => {
                    for (model, value) in levels {
                        if let Some(level) = read_setting(
                            path,
                            &format!("modelThinkingLevels[{model}]"),
                            Some(value),
                            "off, minimal, low, medium, high, xhigh, max, or persistent",
                            read_thinking_level,
                        ) {
                            self.model_thinking_levels.insert(model.clone(), level);
                        }
                    }
                }
                None => log::warn!(
                    "vanora: invalid setting modelThinkingLevels in {}. Expected an object keyed by provider/model.",
                    path.display()
                ),
            }
        }
        if let Some(directory) = read_nonempty_string(path, &fields, "sessionDir") {
            self.session_dir = Some(PathBuf::from(directory));
        }
        if let Some(patterns) = read_setting(
            path,
            "enabledModels",
            fields.get("enabledModels"),
            "an array of strings",
            read_string_array,
        ) {
            self.enabled_models = Some(patterns);
        }
        if let Some(paths) = read_setting(
            path,
            "skills",
            fields.get("skills"),
            "an array of strings",
            read_string_array,
        ) {
            self.skills = Some(paths);
        }
        if let Some(paths) = read_setting(
            path,
            "prompts",
            fields.get("prompts"),
            "an array of strings",
            read_string_array,
        ) {
            self.prompts = Some(paths);
        }
        if let Some(paths) = read_setting(
            path,
            "plugins",
            fields.get("plugins"),
            "an array of strings",
            read_string_array,
        ) {
            self.plugins = Some(paths);
            self.plugins_from_project = workspace.is_some();
        }
        if let Some(subagents) = fields.get("subagents") {
            self.load_subagent_models(path, subagents, workspace.is_some());
        }
        if let Some(enabled) = read_setting(
            path,
            "enableInstallTelemetry",
            fields.get("enableInstallTelemetry"),
            "a boolean",
            Value::as_bool,
        ) {
            self.enable_install_telemetry = enabled;
        }
        if let Some(timeout_ms) = read_setting(
            path,
            "httpIdleTimeoutMs",
            fields.get("httpIdleTimeoutMs"),
            "a non-negative number of milliseconds or \"disabled\"",
            read_http_idle_timeout_ms,
        ) {
            self.http_idle_timeout_ms = timeout_ms;
        }
        if let Some(budget) = read_setting(
            path,
            "maxGoalTokenBudget",
            fields.get("maxGoalTokenBudget"),
            "a positive integer",
            read_safe_positive_integer,
        ) {
            self.max_goal_token_budget = Some(budget);
        }
        if let Some(transport) = read_setting(
            path,
            "transport",
            fields.get("transport"),
            "auto, sse, websocket, or websocket-cached",
            |value| value.as_str().and_then(PreferredTransport::parse_setting),
        ) {
            self.preferred_transport = transport;
        }
        if let Some(warnings) = fields.get("warnings").and_then(Value::as_object)
            && let Some(enabled) = read_setting(
                path,
                "warnings.anthropicExtraUsage",
                warnings.get("anthropicExtraUsage"),
                "a boolean",
                Value::as_bool,
            )
        {
            self.anthropic_extra_usage_warning = enabled;
        }
        if let Some(branch_summary) = fields.get("branchSummary").and_then(Value::as_object)
            && let Some(skip_prompt) = read_setting(
                path,
                "branchSummary.skipPrompt",
                branch_summary.get("skipPrompt"),
                "a boolean",
                Value::as_bool,
            )
        {
            self.branch_summary_skip_prompt = skip_prompt;
        }
        if let Some(subagents) = fields.get("subagents") {
            self.load_subagent_models(path, subagents, workspace.is_some());
        }
        if workspace.is_none()
            && let Some(mode) = fields.get("defaultProjectTrust").and_then(Value::as_str)
        {
            self.trust_project_plugins = mode == "always";
        }
        if workspace.is_none()
            && let Some(trusted) = fields.get("trustedPlugins")
        {
            match trusted.as_object() {
                Some(trusted) => {
                    for (name, hash) in trusted {
                        match hash.as_str() {
                            Some(hash) => {
                                self.trusted_plugins.insert(name.clone(), hash.to_owned());
                            }
                            None => log::warn!(
                                "vanora: invalid setting trustedPlugins[{name}] in {}. Expected a string.",
                                path.display()
                            ),
                        }
                    }
                }
                None => log::warn!(
                    "vanora: invalid setting trustedPlugins in {}. Expected an object keyed by plugin name.",
                    path.display()
                ),
            }
        }
        if let Some(mode) = read_queue_mode(path, &fields, "steeringMode") {
            self.session_defaults.steering_mode = mode;
        }
        if let Some(mode) = read_queue_mode(path, &fields, "followUpMode") {
            self.session_defaults.follow_up_mode = mode;
        }
        if let Some(enabled) = read_enabled(path, &fields, "compaction") {
            self.session_defaults.auto_compaction_enabled = enabled;
        }
        if let Some(enabled) = read_enabled(path, &fields, "webSearch") {
            // A project can disable external searches, but cannot override a
            // user-level opt-out.
            self.web_search_enabled &= enabled;
        }
        // Only the user settings can opt in to sending review evidence to a classifier.
        if workspace.is_none()
            && let Some(review) = read_setting(
                path,
                "actionReview",
                fields.get("actionReview"),
                "an action review settings object",
                |value| serde_json::from_value(value.clone()).ok(),
            )
        {
            self.action_review = review;
        }
        if let Some(enabled) = read_enabled(path, &fields, "retry") {
            self.session_defaults.auto_retry_enabled = enabled;
        }
        if let Some(enabled) = read_enabled(path, &fields, "ultracode") {
            self.session_defaults.ultracode_enabled = enabled;
        }
        if let Some(retry) = fields.get("retry").and_then(Value::as_object) {
            if let Some(max_retries) = read_setting(
                path,
                "retry.maxRetries",
                retry.get("maxRetries"),
                "a non-negative integer",
                |value| {
                    read_safe_non_negative_integer(value)
                        .and_then(|value| u32::try_from(value).ok())
                },
            ) {
                self.session_defaults.retry_max_retries = max_retries;
            }
            if let Some(base_delay_ms) = read_setting(
                path,
                "retry.baseDelayMs",
                retry.get("baseDelayMs"),
                "a non-negative integer",
                read_safe_non_negative_integer,
            ) {
                self.session_defaults.retry_base_delay_ms = base_delay_ms;
            }
            if let Some(max_agent_delay_ms) = read_setting(
                path,
                "retry.maxAgentDelayMs",
                retry.get("maxAgentDelayMs"),
                "a non-negative integer",
                read_safe_non_negative_integer,
            ) {
                self.session_defaults.retry_max_agent_delay_ms = max_agent_delay_ms;
            }
        }
        if let Some(compaction) = fields.get("compaction").and_then(Value::as_object) {
            if let Some(trigger_percent) = read_setting(
                path,
                "compaction.triggerPercent",
                compaction.get("triggerPercent"),
                "an integer from 1 to 100 or null",
                |value| {
                    if value.is_null() {
                        return Some(None);
                    }
                    let percent = u8::try_from(value.as_u64()?).ok()?;
                    (1..=100).contains(&percent).then_some(Some(percent))
                },
            ) {
                self.compaction_trigger_percent = trigger_percent;
                self.compaction_trigger_percent_from_project = workspace.is_some();
            }
            if let Some(reserve_tokens) = read_setting(
                path,
                "compaction.reserveTokens",
                compaction.get("reserveTokens"),
                "a non-negative integer",
                read_safe_non_negative_integer,
            ) {
                self.session_defaults.compaction_reserve_tokens = reserve_tokens;
            }
            if let Some(keep_recent_tokens) = read_setting(
                path,
                "compaction.keepRecentTokens",
                compaction.get("keepRecentTokens"),
                "a non-negative integer",
                read_safe_non_negative_integer,
            ) {
                self.session_defaults.compaction_keep_recent_tokens = keep_recent_tokens;
            }
            if let Some(overrides) = compaction.get("modelOverrides") {
                match overrides.as_object() {
                    Some(overrides) => {
                        for (model, value) in overrides {
                            if let Some(override_tokens) =
                                read_compaction_model_override(path, model, value)
                            {
                                self.compaction_model_overrides
                                    .entry(model.clone())
                                    .or_default()
                                    .merge(override_tokens);
                            }
                        }
                    }
                    None => log::warn!(
                        "vanora: invalid setting compaction.modelOverrides in {}. Expected an object keyed by provider/model.",
                        path.display()
                    ),
                }
            }
        }
        if let Some(provider_retry) = read_provider_retry(path, &fields) {
            self.provider_retry.merge(provider_retry);
        }
        if let Some(notifications) = read_notifications(path, &fields) {
            if let Some(mode) = read_notification_mode(path, notifications, "taskCompletion") {
                self.task_completion_notification_mode = mode;
            }
            if let Some(mode) = read_notification_mode(path, notifications, "inputRequest") {
                self.input_request_notification_mode = mode;
            }
        }
        if let Some(full) = read_setting(
            path,
            "toolExposure",
            fields.get("toolExposure"),
            "compact or full",
            |value| match value.as_str() {
                Some("compact") => Some(false),
                Some("full") => Some(true),
                _ => None,
            },
        ) {
            self.full_tool_catalog = full;
        }
        if let Some(codemode) = fields.get("codemode").and_then(Value::as_object) {
            if let Some(mode) = read_setting(
                path,
                "codemode.mode",
                codemode.get("mode"),
                "on or only",
                |value| match value.as_str() {
                    Some("on") => Some(CodeModeMode::On),
                    Some("only") => Some(CodeModeMode::Only),
                    _ => None,
                },
            ) {
                self.session_defaults.codemode_mode = mode;
            }
            if let Some(budget) = read_setting(
                path,
                "codemode.inlineBudget",
                codemode.get("inlineBudget"),
                "a non-negative integer",
                |value| value.as_u64().and_then(|value| usize::try_from(value).ok()),
            ) {
                self.session_defaults.codemode_inline_budget = Some(budget);
            }
            if let Some(workers) =
                read_script_workers(path, "codemode.workers", codemode, workspace.is_some())
            {
                self.codemode_workers = Some(workers);
            }
        }
        if let Some(workflow) = fields.get("workflow").and_then(Value::as_object)
            && let Some(workers) =
                read_script_workers(path, "workflow.workers", workflow, workspace.is_some())
        {
            self.workflow_workers = Some(workers);
        }
    }
}

fn read_notifications<'a>(
    path: &Path,
    fields: &'a Map<String, Value>,
) -> Option<&'a Map<String, Value>> {
    let value = fields.get("notifications")?;
    let notifications = value.as_object();
    if notifications.is_none() {
        log::warn!(
            "vanora: invalid setting notifications in {}. Expected an object.",
            path.display()
        );
    }
    notifications
}

fn read_notification_mode(
    path: &Path,
    notifications: &Map<String, Value>,
    key: &str,
) -> Option<TaskCompletionNotificationMode> {
    read_setting(
        path,
        &format!("notifications.{key}"),
        notifications.get(key),
        "always, background, or off",
        |value| {
            value
                .as_str()
                .and_then(TaskCompletionNotificationMode::parse)
        },
    )
}

fn read_script_workers(
    path: &Path,
    key: &str,
    section: &Map<String, Value>,
    project: bool,
) -> Option<usize> {
    let workers = read_setting(path, key, section.get("workers"), "an integer", |value| {
        value.as_u64()
    })?;
    if project {
        // Every session of a Core shares the pool, so one project does not decide its size.
        log::warn!(
            "vanora: ignoring setting {key} in {}. Set it in the user settings.",
            path.display()
        );
        return None;
    }
    Some(crate::runtime::js_sandbox::normalize_script_workers(
        workers,
    ))
}

fn model_key(provider_id: &str, model_id: &str) -> String {
    format!("{provider_id}/{model_id}")
}

fn read_compaction_model_override(
    path: &Path,
    model: &str,
    value: &Value,
) -> Option<CompactionModelOverride> {
    let entry = read_setting(
        path,
        &format!("compaction.modelOverrides[{model}]"),
        Some(value),
        "an object",
        Value::as_object,
    )?;
    let mut override_tokens = CompactionModelOverride::default();
    if let Some(reserve_tokens) = read_setting(
        path,
        &format!("compaction.modelOverrides[{model}].reserveTokens"),
        entry.get("reserveTokens"),
        "a non-negative integer",
        read_safe_non_negative_integer,
    ) {
        override_tokens.reserve_tokens = Some(reserve_tokens);
    }
    if let Some(keep_recent_tokens) = read_setting(
        path,
        &format!("compaction.modelOverrides[{model}].keepRecentTokens"),
        entry.get("keepRecentTokens"),
        "a non-negative integer",
        read_safe_non_negative_integer,
    ) {
        override_tokens.keep_recent_tokens = Some(keep_recent_tokens);
    }
    Some(override_tokens)
}

fn json_value<T: serde::Serialize>(value: &T) -> serde_json::Value {
    serde_json::to_value(value).unwrap_or(serde_json::Value::Null)
}

fn resolve_session_dir(directory: &Path, working_directory: &Path) -> Result<PathBuf> {
    let directory = expand_home_directory(directory)?;
    Ok(if directory.is_absolute() {
        directory
    } else {
        working_directory.join(directory)
    })
}

fn expand_home_directory(directory: &Path) -> Result<PathBuf> {
    let Some(text) = directory.to_str() else {
        return Ok(directory.to_path_buf());
    };
    if text != "~" && !text.starts_with("~/") && !text.starts_with("~\\") {
        return Ok(directory.to_path_buf());
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .context("cannot expand `~` in sessionDir because the home directory is unknown")?;
    if text == "~" {
        return Ok(home);
    }
    Ok(home.join(&text[2..]))
}

fn read_settings(path: &Path, workspace: Option<&Path>) -> Result<Option<Map<String, Value>>> {
    let target = match path.canonicalize() {
        Ok(target) => target,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if let Some(workspace) = workspace {
        let root = workspace
            .canonicalize()
            .context("resolve workspace directory")?;
        ensure!(
            target.starts_with(root),
            "project settings resolve outside the workspace"
        );
    }

    let metadata = target.metadata()?;
    ensure!(metadata.is_file(), "expected a regular file");
    ensure!(
        metadata.len() <= MAX_SETTINGS_BYTES,
        "settings file exceeds 1 MiB"
    );

    let mut text = String::new();
    File::open(target)?
        .take(MAX_SETTINGS_BYTES + 1)
        .read_to_string(&mut text)?;
    ensure!(
        text.len() as u64 <= MAX_SETTINGS_BYTES,
        "settings file exceeds 1 MiB"
    );
    parse_settings_object(split_settings_bom(&text).1, path).map(Some)
}

fn read_setting<'a, T>(
    path: &Path,
    key: &str,
    value: Option<&'a Value>,
    expected: &str,
    parse: impl FnOnce(&'a Value) -> Option<T>,
) -> Option<T> {
    match parse(value?) {
        Some(value) => Some(value),
        None => {
            log::warn!(
                "vanora: invalid setting {key} in {}. Expected {expected}.",
                path.display()
            );
            None
        }
    }
}

/// TypeBox schemas in Pi cap integer settings at JavaScript's safe integer range.
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

fn read_safe_non_negative_integer(value: &Value) -> Option<u64> {
    value.as_u64().filter(|value| *value <= MAX_SAFE_INTEGER)
}

fn read_safe_positive_integer(value: &Value) -> Option<u64> {
    read_safe_non_negative_integer(value).filter(|value| *value > 0)
}

fn read_http_idle_timeout_ms(value: &Value) -> Option<u64> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.eq_ignore_ascii_case("disabled") {
                return Some(0);
            }
            if trimmed.is_empty() {
                return None;
            }
            timeout_milliseconds(trimmed.parse().ok()?)
        }
        Value::Number(number) => timeout_milliseconds(number.as_f64()?),
        _ => None,
    }
}

fn timeout_milliseconds(milliseconds: f64) -> Option<u64> {
    (milliseconds.is_finite() && milliseconds >= 0.0).then(|| milliseconds.floor() as u64)
}

/// Render an HTTP idle timeout the way Pi's settings picker labels it.
pub fn format_http_idle_timeout(timeout_ms: u64) -> String {
    match timeout_ms {
        0 => "disabled".to_owned(),
        30_000 => "30 sec".to_owned(),
        60_000 => "1 min".to_owned(),
        120_000 => "2 min".to_owned(),
        300_000 => "5 min".to_owned(),
        other => format!("{} sec", other / 1000),
    }
}

fn read_string_array(value: &Value) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|item| item.as_str().map(str::to_owned))
        .collect()
}

fn read_nonempty_string(path: &Path, fields: &Map<String, Value>, key: &str) -> Option<String> {
    read_setting(path, key, fields.get(key), "a non-empty string", |value| {
        value
            .as_str()
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned)
    })
}

fn read_queue_mode(path: &Path, fields: &Map<String, Value>, key: &str) -> Option<QueueMode> {
    read_setting(
        path,
        key,
        fields.get(key),
        "all or one-at-a-time",
        |value| QueueMode::deserialize(value).ok(),
    )
}

fn read_thinking_level(value: &Value) -> Option<ThinkingSelection> {
    if value.as_str() == Some("off") {
        return Some(ThinkingSelection::Off);
    }
    ThinkingLevel::deserialize(value)
        .ok()
        .map(ThinkingSelection::Level)
}

fn read_enabled(path: &Path, fields: &Map<String, Value>, key: &str) -> Option<bool> {
    let section = read_setting(path, key, fields.get(key), "an object", Value::as_object)?;
    read_setting(
        path,
        &format!("{key}.enabled"),
        section.get("enabled"),
        "a boolean",
        Value::as_bool,
    )
}

/// Parse the `VANORA_TELEMETRY` install-telemetry override. `None` means the
/// value is unrecognized, so the settings file decides.
fn parse_install_telemetry_env(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" => Some(true),
        "0" | "false" | "no" => Some(false),
        _ => None,
    }
}

/// Resolve install telemetry from the stored setting and a `VANORA_TELEMETRY`
/// value. An unrecognized environment value is ignored.
fn resolve_install_telemetry(setting: bool, telemetry_env: Option<&str>) -> bool {
    telemetry_env
        .and_then(parse_install_telemetry_env)
        .unwrap_or(setting)
}

/// Resolve the global user settings file (`~/.vanora/settings.json`).
///
/// The location matches the reader: `HOME`, falling back to `USERPROFILE`.
pub fn user_settings_path() -> Result<PathBuf> {
    if let Some(agent_dir) = crate::runtime::explicit_agent_dir() {
        return Ok(agent_dir.join("settings.json"));
    }
    user_settings_path_from(std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")))
}

fn user_settings_path_from(home: Option<OsString>) -> Result<PathBuf> {
    let home = home
        .filter(|home| !home.is_empty())
        .context("cannot locate the home directory for Vanora settings")?;
    Ok(PathBuf::from(home).join(".vanora").join("settings.json"))
}

/// Persist `enabledModels` in the global user settings file.
///
/// Other keys, unknown keys, and their original formatting are preserved. The
/// file is replaced atomically only after the complete new document validates.
pub fn persist_enabled_models(models: &[String]) -> Result<()> {
    persist_enabled_models_at(&user_settings_path()?, models)
}

/// Persist `enabledModels` in an explicit settings file.
///
/// This is the testable form of [`persist_enabled_models`]. Missing parent
/// directories are created with owner-only permissions on Unix.
pub fn persist_enabled_models_at(path: &Path, models: &[String]) -> Result<()> {
    edit_enabled_models(path, Some(models))
        .with_context(|| format!("save enabledModels in {}", path.display()))
}

/// Remove `enabledModels` from the global user settings file. A missing file is
/// already clear and is not created.
pub fn clear_enabled_models() -> Result<()> {
    clear_enabled_models_at(&user_settings_path()?)
}

/// Remove `enabledModels` from an explicit settings file. A missing file is a
/// no-op; malformed JSON is reported without modifying the file.
pub fn clear_enabled_models_at(path: &Path) -> Result<()> {
    edit_enabled_models(path, None)
        .with_context(|| format!("clear enabledModels in {}", path.display()))
}

/// Set or remove a model for one subagent role, preserving its other settings.
pub fn persist_subagent_role_model_at(path: &Path, role: &str, model: Option<&str>) -> Result<()> {
    if model.is_none() && !settings_parent(path).try_exists()? {
        return Ok(());
    }
    edit_settings_value_at(path, "subagents", |current| {
        if let Some(model) = model {
            let subagents = current
                .get_or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .context("subagents must contain a JSON object")?;
            let roles = subagents
                .entry("roles")
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .context("subagents.roles must contain a JSON object")?;
            roles
                .entry(role)
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .context("subagent role must contain a JSON object")?
                .insert("model".to_owned(), Value::String(model.to_owned()));
        } else if let Some(role) = current
            .as_mut()
            .and_then(|subagents| subagents.get_mut("roles"))
            .and_then(|roles| roles.get_mut(role))
            .and_then(Value::as_object_mut)
        {
            role.remove("model");
        }
        Ok(())
    })
    .with_context(|| format!("save subagent role {role:?} in {}", path.display()))
}

/// Persist `httpIdleTimeoutMs` in an explicit settings file. `None` removes the
/// key.
///
/// Other keys, unknown keys, and their original formatting are preserved. The
/// file is replaced atomically only after the complete new document validates.
pub fn persist_http_idle_timeout_at(path: &Path, timeout_ms: Option<u64>) -> Result<()> {
    edit_http_idle_timeout(path, timeout_ms)
        .with_context(|| format!("save httpIdleTimeoutMs in {}", path.display()))
}

/// Read `httpIdleTimeoutMs` from an explicit settings file.
///
/// A missing file or key reads as `None`; a malformed file or an invalid value
/// is reported as an error.
pub fn http_idle_timeout_at(path: &Path) -> Result<Option<u64>> {
    let Some(text) = read_settings_text(path)? else {
        return Ok(None);
    };
    let (_, body) = split_settings_bom(&text);
    let fields = parse_settings_object(body, path)?;
    let Some(value) = fields.get("httpIdleTimeoutMs") else {
        return Ok(None);
    };
    read_http_idle_timeout_ms(value)
        .map(Some)
        .with_context(|| format!("invalid httpIdleTimeoutMs in {}", path.display()))
}

fn edit_http_idle_timeout(path: &Path, timeout_ms: Option<u64>) -> Result<()> {
    set_settings_value_at(
        path,
        "httpIdleTimeoutMs",
        timeout_ms.map(serde_json::to_value).transpose()?,
    )
}

/// Persist `enableInstallTelemetry` in an explicit settings file. `None` removes
/// the key.
///
/// Other keys, unknown keys, and their original formatting are preserved. The
/// file is replaced atomically only after the complete new document validates.
pub fn persist_install_telemetry_at(path: &Path, enabled: Option<bool>) -> Result<()> {
    edit_install_telemetry(path, enabled)
        .with_context(|| format!("save enableInstallTelemetry in {}", path.display()))
}

/// Read `enableInstallTelemetry` from an explicit settings file.
///
/// A missing file or key reads as `None`; a malformed file or a non-boolean
/// value is reported as an error.
pub fn read_install_telemetry_at(path: &Path) -> Result<Option<bool>> {
    let Some(text) = read_settings_text(path)? else {
        return Ok(None);
    };
    let (_, body) = split_settings_bom(&text);
    let fields = parse_settings_object(body, path)?;
    let Some(value) = fields.get("enableInstallTelemetry") else {
        return Ok(None);
    };
    value
        .as_bool()
        .map(Some)
        .with_context(|| format!("invalid enableInstallTelemetry in {}", path.display()))
}

fn edit_install_telemetry(path: &Path, enabled: Option<bool>) -> Result<()> {
    set_settings_value_at(
        path,
        "enableInstallTelemetry",
        enabled.map(serde_json::to_value).transpose()?,
    )
}

/// Persist `transport` in an explicit settings file. `None` removes the key.
///
/// Other keys, unknown keys, and their original formatting are preserved. The
/// file is replaced atomically only after the complete new document validates.
pub fn persist_preferred_transport_at(
    path: &Path,
    transport: Option<PreferredTransport>,
) -> Result<()> {
    edit_preferred_transport(path, transport)
        .with_context(|| format!("save transport in {}", path.display()))
}

/// Read `transport` from an explicit settings file.
///
/// A missing file or key reads as `None`; a malformed file or an invalid value
/// is reported as an error.
pub fn read_preferred_transport_at(path: &Path) -> Result<Option<PreferredTransport>> {
    let Some(text) = read_settings_text(path)? else {
        return Ok(None);
    };
    let (_, body) = split_settings_bom(&text);
    let fields = parse_settings_object(body, path)?;
    let Some(value) = fields.get("transport") else {
        return Ok(None);
    };
    value
        .as_str()
        .and_then(PreferredTransport::parse_setting)
        .map(Some)
        .with_context(|| format!("invalid transport in {}", path.display()))
}

fn edit_preferred_transport(path: &Path, transport: Option<PreferredTransport>) -> Result<()> {
    set_settings_value_at(
        path,
        "transport",
        transport.map(serde_json::to_value).transpose()?,
    )
}

/// Persist `warnings.anthropicExtraUsage` in an explicit settings file. `None`
/// removes the key and drops the `warnings` object when it becomes empty.
///
/// Other keys, unknown keys, and their original formatting are preserved. The
/// file is replaced atomically only after the complete new document validates.
pub fn persist_anthropic_extra_usage_warning_at(path: &Path, enabled: Option<bool>) -> Result<()> {
    edit_anthropic_extra_usage_warning(path, enabled)
        .with_context(|| format!("save warnings.anthropicExtraUsage in {}", path.display()))
}

/// Read `warnings.anthropicExtraUsage` from an explicit settings file.
///
/// A missing file, `warnings` object, or key reads as `None`; a malformed file
/// or a non-boolean value is reported as an error.
pub fn read_anthropic_extra_usage_warning_at(path: &Path) -> Result<Option<bool>> {
    let Some(text) = read_settings_text(path)? else {
        return Ok(None);
    };
    let (_, body) = split_settings_bom(&text);
    let fields = parse_settings_object(body, path)?;
    let Some(warnings) = fields.get("warnings").and_then(Value::as_object) else {
        return Ok(None);
    };
    let Some(value) = warnings.get("anthropicExtraUsage") else {
        return Ok(None);
    };
    value
        .as_bool()
        .map(Some)
        .with_context(|| format!("invalid warnings.anthropicExtraUsage in {}", path.display()))
}

fn edit_anthropic_extra_usage_warning(path: &Path, enabled: Option<bool>) -> Result<()> {
    edit_settings_member(
        path,
        "warnings",
        "anthropicExtraUsage",
        enabled.map(serde_json::to_value).transpose()?,
    )
}

/// Read the per-model thinking overrides from an explicit settings file.
///
/// A missing file or a missing `modelThinkingLevels` object reads as empty.
/// Invalid entries are reported and skipped, matching [`VanoraSettings::load`].
pub fn read_model_thinking_levels_at(path: &Path) -> Result<BTreeMap<String, ThinkingSelection>> {
    let Some(text) = read_settings_text(path)? else {
        return Ok(BTreeMap::new());
    };
    let (_, body) = split_settings_bom(&text);
    let fields = parse_settings_object(body, path)?;
    let Some(levels) = fields.get("modelThinkingLevels") else {
        return Ok(BTreeMap::new());
    };
    let Some(levels) = levels.as_object() else {
        return Ok(BTreeMap::new());
    };

    let mut levels_by_model = BTreeMap::new();
    for (model, value) in levels {
        if let Some(level) = read_setting(
            path,
            &format!("modelThinkingLevels[{model}]"),
            Some(value),
            "off, minimal, low, medium, high, xhigh, max, or persistent",
            read_thinking_level,
        ) {
            levels_by_model.insert(model.clone(), level);
        }
    }
    Ok(levels_by_model)
}

/// Persist or remove one `modelThinkingLevels` entry in an explicit settings
/// file. `None` removes the model's override and drops the section when it
/// becomes empty.
///
/// Other keys, unknown keys, and their original formatting are preserved. The
/// file is replaced atomically only after the complete new document validates.
pub fn persist_model_thinking_level_at(
    path: &Path,
    model: &str,
    level: Option<ThinkingSelection>,
) -> Result<()> {
    ensure!(!model.trim().is_empty(), "model key must not be empty");
    let encoded = level.map(thinking_selection_setting_value).transpose()?;
    edit_model_thinking_level(path, model, encoded.as_deref())
        .with_context(|| format!("save modelThinkingLevels[{model}] in {}", path.display()))
}

fn edit_model_thinking_level(path: &Path, model: &str, encoded: Option<&str>) -> Result<()> {
    edit_settings_member(
        path,
        "modelThinkingLevels",
        model,
        encoded.map(serde_json::to_value).transpose()?,
    )
}

fn thinking_selection_setting_value(selection: ThinkingSelection) -> Result<String> {
    let value = match selection {
        ThinkingSelection::Unspecified => {
            bail!("the provider default is not a per-model thinking level")
        }
        ThinkingSelection::Off => return Ok("off".to_owned()),
        ThinkingSelection::Level(level) => level,
    };
    serde_json::to_value(value)
        .context("serialize thinking level")?
        .as_str()
        .map(str::to_owned)
        .context("serialize thinking level")
}

fn edit_enabled_models(path: &Path, models: Option<&[String]>) -> Result<()> {
    set_settings_value_at(
        path,
        "enabledModels",
        models.map(serde_json::to_value).transpose()?,
    )
}

/// Rewrite saved model selections that the catalog no longer offers.
///
/// A saved selection is external data: when a provider renames or removes a
/// model, the settings file keeps naming one that cannot run, so every start
/// resolves it again. Entries that name an unavailable model are rewritten to
/// the selection the runtime resolved instead, and the replaced pairs are
/// returned for reporting.
pub fn repair_saved_model_references_at(
    path: &Path,
    available: &[(&str, &str)],
    resolved: (&str, &str),
) -> Result<Vec<(String, String)>> {
    let resolved_selector = format!("{}/{}", resolved.0, resolved.1);
    // A bare selector names a model without its provider; some providers use
    // slash-containing ids, so match the qualified form first.
    let stale = |selector: &str| -> Option<String> {
        // A selection for another provider or account is left alone: this run
        // cannot know whether that catalog still offers it.
        if let Some((provider, _)) = selector.split_once('/')
            && provider != resolved.0
        {
            return None;
        }
        let qualified = selector.split_once('/').is_some_and(|(provider, model)| {
            available
                .iter()
                .any(|(candidate, id)| *candidate == provider && *id == model)
        });
        let bare = available.iter().any(|(_, id)| *id == selector);
        (!qualified && !bare).then(|| resolved_selector.clone())
    };

    let mut replaced = Vec::new();
    edit_settings_value_at(path, "defaultModel", |current| {
        if let Some(Value::String(selector)) = current.clone()
            && let Some(replacement) = stale(&selector)
        {
            replaced.push((selector, replacement.clone()));
            *current = Some(Value::String(replacement));
        }
        Ok(())
    })?;
    edit_settings_value_at(path, "modelThinkingLevels", |current| {
        let Some(Value::Object(levels)) = current else {
            return Ok(());
        };
        for selector in levels.keys().cloned().collect::<Vec<_>>() {
            if let Some(replacement) = stale(&selector) {
                let level = levels.shift_remove(&selector).expect("key was just read");
                // The live entry wins: a saved level for the model in use is a
                // current preference, while the stale key only names one that
                // no longer exists.
                levels.entry(replacement.clone()).or_insert(level);
                replaced.push((selector, replacement));
            }
        }
        Ok(())
    })?;
    edit_settings_value_at(path, "compaction", |current| {
        let Some(Value::Object(compaction)) = current else {
            return Ok(());
        };
        let Some(Value::Object(overrides)) = compaction.get_mut("modelOverrides") else {
            return Ok(());
        };
        for selector in overrides.keys().cloned().collect::<Vec<_>>() {
            if let Some(replacement) = stale(&selector) {
                let entry = overrides
                    .shift_remove(&selector)
                    .expect("key was just read");
                overrides.entry(replacement.clone()).or_insert(entry);
                replaced.push((selector, replacement));
            }
        }
        Ok(())
    })?;
    edit_settings_value_at(path, "subagents", |current| {
        let Some(Value::Object(subagents)) = current else {
            return Ok(());
        };
        let mut rewrite = |entry: &mut Value| {
            if let Some(Value::String(selector)) = entry.get("model").cloned()
                && let Some(replacement) = stale(&selector)
            {
                entry["model"] = Value::String(replacement.clone());
                replaced.push((selector, replacement));
            }
        };
        if let Some(model) = subagents.get_mut("model") {
            rewrite(model);
        }
        if let Some(Value::Object(roles)) = subagents.get_mut("roles") {
            for role in roles.values_mut() {
                rewrite(role);
            }
        }
        Ok(())
    })?;
    Ok(replaced)
}

/// Opaque revision of the user settings file contents.
pub fn settings_revision_at(path: &Path) -> Result<String> {
    let text = read_settings_text(path)?.unwrap_or_default();
    Ok(settings_revision_from_text(&text))
}

fn settings_revision_from_text(text: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn validate_settings_patch(patch: &Map<String, Value>) -> Result<()> {
    for (key, value) in patch {
        match key.as_str() {
            "subagents" => {
                let object = value
                    .as_object()
                    .context("settings patch subagents must be an object")?;
                for (field, value) in object {
                    match field.as_str() {
                        "model" => ensure!(
                            value.is_null() || value.is_string(),
                            "settings patch subagents.model must be a string or null"
                        ),
                        "notifyParent" => ensure!(
                            value.is_boolean(),
                            "settings patch subagents.notifyParent must be a boolean"
                        ),
                        "promptIntegration" => ensure!(
                            value.is_boolean(),
                            "settings patch subagents.promptIntegration must be a boolean"
                        ),
                        "stallNoticeMinutes" => ensure!(
                            value.as_u64().is_some(),
                            "settings patch subagents.stallNoticeMinutes must be a whole number"
                        ),
                        "retentionDays" => ensure!(
                            value.as_u64().is_some_and(|days| days > 0),
                            "settings patch subagents.retentionDays must be a positive whole number"
                        ),
                        "roles" => {
                            let roles = value
                                .as_object()
                                .context("settings patch subagents.roles must be an object")?;
                            for (role, entry) in roles {
                                ensure!(
                                    !role.trim().is_empty(),
                                    "settings patch role name must not be empty"
                                );
                                let entry = entry.as_object().context(
                                    "settings patch subagents.roles.<role> must be an object",
                                )?;
                                if let Some(model) = entry.get("model") {
                                    ensure!(
                                        model.is_null() || model.is_string(),
                                        "settings patch subagents.roles.{role}.model must be a string or null"
                                    );
                                }
                            }
                        }
                        other => bail!("unsupported subagent setting {other:?}"),
                    }
                }
            }
            "images" => {
                let object = value
                    .as_object()
                    .context("settings patch images must be an object")?;
                if let Some(auto_resize) = object.get("autoResize") {
                    ensure!(
                        auto_resize.is_boolean(),
                        "settings patch images.autoResize must be a boolean"
                    );
                }
            }
            "enabledModels" => {
                if !value.is_null() {
                    let models = value
                        .as_array()
                        .context("settings patch enabledModels must be an array or null")?;
                    ensure!(
                        models.iter().all(Value::is_string),
                        "settings patch enabledModels entries must be strings"
                    );
                }
            }
            "defaultThinkingLevel" => {
                if !value.is_null() {
                    ensure!(
                        matches!(
                            value.as_str(),
                            Some("off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max")
                        ),
                        "settings patch defaultThinkingLevel is invalid"
                    );
                }
            }
            "defaultPermissions" => {
                ensure!(
                    value.is_null()
                        || matches!(
                            value.as_str(),
                            Some(
                                "ask-for-approval"
                                    | "approve-for-me"
                                    | "approve-for-me-with-network"
                                    | "full-access"
                                    | "read-only"
                                    | "custom"
                            )
                        ),
                    "settings patch defaultPermissions is invalid"
                );
            }
            "notifications" => {
                let object = value
                    .as_object()
                    .context("settings patch notifications must be an object")?;
                for (field, value) in object {
                    if matches!(field.as_str(), "taskCompletion" | "inputRequest") {
                        ensure!(
                            matches!(value.as_str(), Some("background" | "always" | "off")),
                            "settings patch notifications.{field} is invalid"
                        );
                    }
                }
            }
            "remote" => ensure!(
                value.is_null() || value.is_object(),
                "settings patch remote must be an object or null"
            ),
            _ => {}
        }
    }
    Ok(())
}

fn merge_settings_patch(target: &mut Map<String, Value>, patch: &Map<String, Value>) -> Result<()> {
    for (key, value) in patch {
        if value.is_null() {
            target.shift_remove(key);
        } else if let Some(incoming) = value.as_object() {
            let had_keys = !incoming.is_empty();
            let entry = target
                .entry(key.clone())
                .or_insert_with(|| Value::Object(Map::new()));
            if !entry.is_object() {
                *entry = Value::Object(Map::new());
            }
            let existing = entry.as_object_mut().expect("entry is an object");
            merge_settings_patch(existing, incoming)?;
            let empty = existing.is_empty();
            if had_keys && empty {
                target.shift_remove(key);
            }
        } else {
            target.insert(key.clone(), value.clone());
        }
    }
    Ok(())
}

/// Follow links to a settings file once, before it is locked, so that saving replaces the file
/// they lead to and keeps the links.
///
/// The user's own files can link to any place. Every other file is taken as
/// `<workspace>/.vanora/<file>` and has to stay inside its workspace, like the project settings
/// that are read.
fn resolve_settings_link(path: &Path) -> Result<PathBuf> {
    const MAX_LINKS: usize = 40;
    let is_link =
        |path: &Path| fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_symlink());
    let directory = settings_parent(path);
    if !is_link(path) && !is_link(directory) {
        return Ok(path.to_owned());
    }

    // `canonicalize` cannot follow a link to a file that has yet to be created.
    let mut target = path.to_owned();
    for _ in 0..MAX_LINKS {
        if !is_link(&target) {
            break;
        }
        let next = fs::read_link(&target).with_context(|| format!("read {}", target.display()))?;
        target = settings_parent(&target).join(next);
    }
    ensure!(!is_link(&target), "{} has too many links", path.display());
    let name = target
        .file_name()
        .context("settings path has no file name")?;
    let target = dunce::canonicalize(settings_parent(&target))
        .with_context(|| format!("resolve {}", path.display()))?
        .join(name);

    let is_user_file = crate::runtime::resolve_agent_dir().is_ok_and(|user| user == directory);
    if !is_user_file {
        let workspace = dunce::canonicalize(settings_parent(directory))
            .context("resolve workspace directory")?;
        ensure!(
            target.starts_with(workspace),
            "project settings resolve outside the workspace"
        );
    }
    Ok(target)
}

/// Check an edited settings document and replace the file with it.
fn save_edited_settings(path: &Path, content: &str) -> Result<()> {
    parse_settings_object(split_settings_bom(content).1, path)
        .context("validate updated settings")?;
    ensure!(
        content.len() as u64 <= MAX_SETTINGS_BYTES,
        "{} exceeds the 1 MiB settings limit",
        path.display()
    );
    write_settings_file(path, content)
}

/// Atomically merge a user-settings patch under the shared settings lock.
/// Unknown existing keys are preserved, and so are the comments and formatting
/// outside the top-level members that change. A supplied `expected_revision`
/// must equal the file revision the client last read, otherwise the write is
/// rejected with a `settings_revision_conflict` error.
pub fn patch_user_settings_at(
    path: &Path,
    patch: &Value,
    expected_revision: Option<&str>,
) -> Result<(String, Value)> {
    let patch = patch
        .as_object()
        .context("settings patch must be a JSON object")?;
    validate_settings_patch(patch)?;
    let path = &resolve_settings_link(path)?;
    let _lock = lock_settings_file(path)?;
    let existing_text = read_settings_text(path)?.unwrap_or_default();
    let revision = settings_revision_from_text(&existing_text);
    if let Some(expected) = expected_revision
        && expected != revision
    {
        bail!("settings_revision_conflict: settings changed since revision {expected}");
    }
    let (bom, body) = split_settings_bom(&existing_text);
    let mut body = match body.trim() {
        "" => "{\n}\n",
        _ => body,
    }
    .to_owned();
    let original = parse_settings_object(&body, path)?;
    let mut fields = original.clone();
    merge_settings_patch(&mut fields, patch)?;
    if fields == original {
        return Ok((revision, Value::Object(fields)));
    }
    for key in patch.keys() {
        let value = fields.get(key);
        if value == original.get(key) {
            continue;
        }
        let json = crate::runtime::strip_json_comments(&body);
        body = match value {
            Some(value) => set_top_level_member(&body, &json, key, &serde_json::to_string(value)?)?,
            None => remove_top_level_member(&body, &json, key)?
                .context("find settings member to remove")?,
        };
    }
    let content = format!("{bom}{body}");
    save_edited_settings(path, &content)?;
    Ok((settings_revision_from_text(&content), Value::Object(fields)))
}

/// Read a settings object, treating a missing file as empty.
pub fn read_settings_value_at(path: &Path) -> Result<Value> {
    let Some(text) = read_settings_text(path)? else {
        return Ok(Value::Object(Map::new()));
    };
    parse_settings_object(split_settings_bom(&text).1, path).map(Value::Object)
}

/// Read the Core's user default for resizing images before provider requests.
pub fn image_auto_resize_default_at(path: &Path) -> Result<Option<bool>> {
    Ok(read_settings_value_at(path)?["images"]["autoResize"].as_bool())
}

/// Persist the Core's image auto-resize default without changing other image preferences.
pub fn set_image_auto_resize_default_at(path: &Path, enabled: bool) -> Result<()> {
    edit_settings_value_at(path, "images", |current| {
        current
            .get_or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
            .context("Vanora settings images must contain a JSON object")?
            .insert("autoResize".to_owned(), Value::Bool(enabled));
        Ok(())
    })
}

pub(crate) fn read_user_settings_value(path: &Path, key: &str) -> Result<Option<Value>> {
    Ok(read_settings(path, None)?.and_then(|mut settings| settings.remove(key)))
}

/// Read, edit, and atomically persist a top-level settings member under one file lock.
/// Assigning None removes that member. Other top-level values are preserved.
pub fn edit_settings_value_at<T>(
    path: &Path,
    key: &str,
    edit: impl FnOnce(&mut Option<Value>) -> Result<T>,
) -> Result<T> {
    let path = &resolve_settings_link(path)?;
    let _lock = lock_settings_file(path)?;
    let existing = read_settings_text(path)?;
    let (bom, body) = split_settings_bom(existing.as_deref().unwrap_or("{\n}\n"));
    let json = crate::runtime::strip_json_comments(body);
    let mut fields = parse_settings_object(&json, path)?;
    let original = fields.remove(key);
    let mut value = original.clone();
    let result = edit(&mut value)?;
    if value == original {
        return Ok(result);
    }
    let edited = match value {
        Some(value) => set_top_level_member(body, &json, key, &serde_json::to_string(&value)?)?,
        None => {
            remove_top_level_member(body, &json, key)?.context("find settings member to remove")?
        }
    };
    save_edited_settings(path, &(bom.to_owned() + &edited))?;
    Ok(result)
}

/// Set or remove a top-level settings member under the shared settings lock.
pub fn set_settings_value_at(path: &Path, key: &str, value: Option<Value>) -> Result<()> {
    if value.is_none() && !settings_parent(path).try_exists()? {
        return Ok(());
    }
    edit_settings_value_at(path, key, |current| {
        *current = value;
        Ok(())
    })
}

fn edit_settings_member(path: &Path, section: &str, key: &str, value: Option<Value>) -> Result<()> {
    if value.is_none() && !settings_parent(path).try_exists()? {
        return Ok(());
    }
    edit_settings_value_at(path, section, |current| {
        let mut fields = current
            .as_ref()
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        match value {
            Some(value) => {
                fields.insert(key.to_owned(), value);
            }
            None if fields.shift_remove(key).is_none() => return Ok(()),
            None => {}
        }
        *current = (!fields.is_empty()).then_some(Value::Object(fields));
        Ok(())
    })
}

fn settings_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

pub(crate) fn lock_settings_file(path: &Path) -> Result<File> {
    let parent = settings_parent(path);
    create_settings_directory(parent)?;
    let mut name = OsString::from(".");
    name.push(path.file_name().context("settings path has no file name")?);
    name.push(".lock");
    let lock_path = parent.join(name);
    // Lock a separate file so an atomic replacement keeps all writers on the same lock.
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options
        .open(&lock_path)
        .with_context(|| format!("open {}", lock_path.display()))?;
    lock.lock()
        .with_context(|| format!("lock {}", lock_path.display()))?;
    Ok(lock)
}

fn split_settings_bom(text: &str) -> (&str, &str) {
    match text.strip_prefix(SETTINGS_BOM) {
        Some(body) => (SETTINGS_BOM, body),
        None => ("", text),
    }
}

pub(crate) fn read_settings_text(path: &Path) -> Result<Option<String>> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("read {}", path.display()));
        }
    };
    ensure!(
        metadata.is_file(),
        "{} is not a regular file",
        path.display()
    );
    ensure!(
        metadata.len() <= MAX_SETTINGS_BYTES,
        "{} exceeds the 1 MiB settings limit",
        path.display()
    );

    let mut text = String::new();
    File::open(path)
        .with_context(|| format!("read {}", path.display()))?
        .take(MAX_SETTINGS_BYTES + 1)
        .read_to_string(&mut text)
        .with_context(|| format!("read {}", path.display()))?;
    ensure!(
        text.len() as u64 <= MAX_SETTINGS_BYTES,
        "{} exceeds the 1 MiB settings limit",
        path.display()
    );
    Ok(Some(text))
}

fn parse_settings_object(body: &str, path: &Path) -> Result<Map<String, Value>> {
    let value: Value = serde_json::from_str(body)
        .or_else(|_| serde_json::from_str(&crate::runtime::strip_json_comments(body)))
        .with_context(|| format!("parse {} as JSON", path.display()))?;
    let Value::Object(fields) = value else {
        anyhow::bail!("{} must contain a JSON object", path.display());
    };
    Ok(fields)
}

fn set_top_level_member(body: &str, json: &str, key: &str, encoded: &str) -> Result<String> {
    let object = scan_top_level_object(json)?;
    if let Some(member) = object.members.iter().rev().find(|member| member.key == key) {
        let mut updated = String::with_capacity(body.len() + encoded.len());
        updated.push_str(&body[..member.value_start]);
        updated.push_str(encoded);
        updated.push_str(&body[member.value_end..]);
        return Ok(updated);
    }

    let key = serde_json::to_string(key)?;
    let mut updated = String::with_capacity(body.len() + encoded.len() + key.len() + 16);
    if object.members.is_empty() {
        let multiline = body[..object.close_brace].contains('\n');
        updated.push_str(&body[..=object.open_brace]);
        let interior = object.open_brace + 1..object.close_brace;
        let has_comments = body[interior.clone()] != json[interior];
        if multiline || has_comments {
            updated.push_str("\n  ");
            updated.push_str(&key);
            updated.push_str(": ");
            updated.push_str(encoded);
            if !has_comments {
                updated.push('\n');
            }
        } else {
            updated.push_str(&key);
            updated.push_str(": ");
            updated.push_str(encoded);
        }
        let suffix = if has_comments {
            object.open_brace + 1
        } else {
            object.close_brace
        };
        updated.push_str(&body[suffix..]);
        return Ok(updated);
    }

    let last = object.members.last().expect("checked non-empty object");
    let multiline = body[..object.close_brace].contains('\n');
    updated.push_str(&body[..last.value_end]);
    if multiline {
        updated.push(',');
        updated.push('\n');
        updated.push_str(member_indent(body, last.key_start));
    } else {
        updated.push_str(", ");
    }
    updated.push_str(&key);
    updated.push_str(": ");
    updated.push_str(encoded);
    updated.push_str(&body[last.value_end..]);
    Ok(updated)
}

fn remove_top_level_member(body: &str, json: &str, key: &str) -> Result<Option<String>> {
    let object = scan_top_level_object(json)?;
    let targets = object
        .members
        .iter()
        .filter(|member| member.key == key)
        .collect::<Vec<_>>();
    if targets.is_empty() {
        return Ok(None);
    }

    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    for member in targets {
        let (start, end) = member_removal_range(json, &object, member);
        if let Some(previous) = ranges.last_mut()
            && start <= previous.end
        {
            previous.end = previous.end.max(end);
        } else {
            ranges.push(start..end);
        }
    }
    let mut updated = body.to_owned();
    for range in ranges.into_iter().rev() {
        updated.replace_range(range, "");
    }
    Ok(Some(updated))
}

fn member_indent(body: &str, key_start: usize) -> &str {
    let line_start = body[..key_start].rfind('\n').map_or(0, |index| index + 1);
    let prefix = &body[line_start..key_start];
    let indent_len = prefix
        .bytes()
        .take_while(|byte| matches!(*byte, b' ' | b'\t'))
        .count();
    &prefix[..indent_len]
}

fn member_removal_range(
    body: &str,
    object: &TopLevelObject,
    member: &TopLevelMember,
) -> (usize, usize) {
    let bytes = body.as_bytes();
    let after = skip_json_whitespace(bytes, member.value_end);
    if matches!(bytes.get(after), Some(&b',')) {
        let start = if object.members.first().map(|first| first.key_start) == Some(member.key_start)
        {
            object.open_brace + 1
        } else {
            member_removal_start(body, member)
        };
        return (start, after + 1);
    }

    let previous_end = object
        .members
        .iter()
        .take_while(|candidate| candidate.key_start < member.key_start)
        .last()
        .map(|candidate| candidate.value_end);
    if let Some(previous_end) = previous_end {
        let comma = skip_json_whitespace(bytes, previous_end);
        if matches!(bytes.get(comma), Some(&b',')) {
            return (comma, member.value_end);
        }
    }
    (object.open_brace + 1, member.value_end)
}

fn member_removal_start(body: &str, member: &TopLevelMember) -> usize {
    let line_start = body[..member.key_start]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let prefix = &body[line_start..member.key_start];
    if prefix.bytes().all(|byte| matches!(byte, b' ' | b'\t')) {
        line_start
    } else {
        member.key_start
    }
}

#[derive(Debug)]
struct TopLevelMember {
    key: String,
    key_start: usize,
    value_start: usize,
    value_end: usize,
}

#[derive(Debug)]
struct TopLevelObject {
    open_brace: usize,
    close_brace: usize,
    members: Vec<TopLevelMember>,
}

fn scan_top_level_object(text: &str) -> Result<TopLevelObject> {
    let bytes = text.as_bytes();
    let mut index = skip_json_whitespace(bytes, 0);
    ensure!(
        matches!(bytes.get(index), Some(&b'{')),
        "settings JSON must be an object"
    );
    let open_brace = index;
    index += 1;
    let mut members = Vec::new();
    loop {
        index = skip_json_whitespace(bytes, index);
        match bytes.get(index) {
            Some(&b'}') => {
                let close_brace = index;
                index = skip_json_whitespace(bytes, index + 1);
                ensure!(
                    index == bytes.len(),
                    "unexpected content after settings object"
                );
                return Ok(TopLevelObject {
                    open_brace,
                    close_brace,
                    members,
                });
            }
            Some(&b'"') => {}
            _ => anyhow::bail!("expected a settings key"),
        }

        let key_start = index;
        let (key, after_key) = scan_json_string(text, index)?;
        index = skip_json_whitespace(bytes, after_key);
        ensure!(
            matches!(bytes.get(index), Some(&b':')),
            "expected ':' after settings key"
        );
        index = skip_json_whitespace(bytes, index + 1);
        let value_start = index;
        index = scan_json_value_end(text, value_start)?;
        members.push(TopLevelMember {
            key,
            key_start,
            value_start,
            value_end: index,
        });

        index = skip_json_whitespace(bytes, index);
        match bytes.get(index) {
            Some(&b',') => index += 1,
            Some(&b'}') => {}
            _ => anyhow::bail!("expected ',' or '}}' after settings value"),
        }
    }
}

fn skip_json_whitespace(bytes: &[u8], mut index: usize) -> usize {
    while let Some(byte) = bytes.get(index) {
        if !matches!(*byte, b' ' | b'\t' | b'\n' | b'\r') {
            break;
        }
        index += 1;
    }
    index
}

fn scan_json_string(text: &str, start: usize) -> Result<(String, usize)> {
    let bytes = text.as_bytes();
    ensure!(
        matches!(bytes.get(start), Some(&b'"')),
        "expected a JSON string"
    );
    let mut index = start + 1;
    loop {
        match bytes.get(index) {
            None => anyhow::bail!("unterminated JSON string"),
            Some(&b'\\') => index += 2,
            Some(&b'"') => {
                let end = index + 1;
                let value =
                    serde_json::from_str(&text[start..end]).context("decode settings key")?;
                return Ok((value, end));
            }
            Some(_) => index += 1,
        }
    }
}

fn scan_json_value_end(text: &str, start: usize) -> Result<usize> {
    let bytes = text.as_bytes();
    match bytes.get(start) {
        Some(&b'"') => Ok(scan_json_string(text, start)?.1),
        Some(&b'{') | Some(&b'[') => {
            let mut depth = 0_usize;
            let mut index = start;
            while let Some(&byte) = bytes.get(index) {
                match byte {
                    b'"' => index = scan_json_string(text, index)?.1,
                    b'{' | b'[' => {
                        depth += 1;
                        index += 1;
                    }
                    b'}' | b']' => {
                        depth = depth.saturating_sub(1);
                        index += 1;
                        if depth == 0 {
                            return Ok(index);
                        }
                    }
                    _ => index += 1,
                }
            }
            anyhow::bail!("unterminated JSON value")
        }
        Some(_) => {
            let mut index = start;
            while let Some(&byte) = bytes.get(index) {
                if matches!(byte, b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r') {
                    break;
                }
                index += 1;
            }
            ensure!(index > start, "invalid JSON value");
            Ok(index)
        }
        None => anyhow::bail!("missing JSON value"),
    }
}

fn create_settings_directory(parent: &Path) -> Result<()> {
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    match fs::metadata(parent) {
        Ok(metadata) => {
            ensure!(metadata.is_dir(), "{} is not a directory", parent.display());
            return Ok(());
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("read {}", parent.display()));
        }
    }

    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(parent)
        .with_context(|| format!("create {}", parent.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("restrict permissions on {}", parent.display()))?;
    }
    Ok(())
}

pub(crate) fn write_settings_file(path: &Path, content: &str) -> Result<()> {
    let parent = settings_parent(path);
    let mut staged = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("create temporary settings file in {}", parent.display()))?;
    staged
        .write_all(content.as_bytes())
        .and_then(|()| staged.as_file().sync_all())
        .with_context(|| format!("write temporary settings for {}", path.display()))?;
    crate::file_replace::persist(staged, path)
        .with_context(|| format!("replace settings file {}", path.display()))?;
    #[cfg(unix)]
    File::open(parent)
        .and_then(|directory| directory.sync_all())
        .with_context(|| format!("sync settings directory {}", parent.display()))?;
    Ok(())
}

fn read_provider_retry(path: &Path, fields: &Map<String, Value>) -> Option<ProviderRetrySettings> {
    let retry = fields.get("retry")?.as_object()?;
    let provider = retry.get("provider")?;
    let provider = read_setting(
        path,
        "retry.provider",
        Some(provider),
        "an object",
        Value::as_object,
    )?;
    let settings = ProviderRetrySettings {
        max_retries: read_setting(
            path,
            "retry.provider.maxRetries",
            provider.get("maxRetries"),
            "a non-negative integer",
            |value| value.as_u64().and_then(|value| u32::try_from(value).ok()),
        ),
        max_retry_delay_ms: read_setting(
            path,
            "retry.provider.maxRetryDelayMs",
            provider.get("maxRetryDelayMs"),
            "a non-negative integer",
            Value::as_u64,
        ),
        timeout_ms: read_setting(
            path,
            "retry.provider.timeoutMs",
            provider.get("timeoutMs"),
            "a positive integer",
            |value| value.as_u64().filter(|value| *value > 0),
        ),
    };
    (settings.max_retries.is_some()
        || settings.max_retry_delay_ms.is_some()
        || settings.timeout_ms.is_some())
    .then_some(settings)
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use super::*;

    fn write_settings(path: PathBuf, text: &str) -> Result<()> {
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, text)?;
        Ok(())
    }

    /// Serializes settings tests that mutate process environment variables.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Restores process environment variables when a test ends.
    struct ScopedEnv {
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl ScopedEnv {
        fn new() -> Self {
            Self { saved: Vec::new() }
        }

        fn set(&mut self, name: &'static str, value: impl AsRef<std::ffi::OsStr>) {
            self.save(name);
            // SAFETY: settings tests serialize process environment changes on ENV_LOCK.
            unsafe {
                std::env::set_var(name, value);
            }
        }

        fn remove(&mut self, name: &'static str) {
            self.save(name);
            // SAFETY: settings tests serialize process environment changes on ENV_LOCK.
            unsafe {
                std::env::remove_var(name);
            }
        }

        fn save(&mut self, name: &'static str) {
            if self.saved.iter().any(|(saved, _)| *saved == name) {
                return;
            }
            self.saved.push((name, std::env::var_os(name)));
        }
    }

    impl Drop for ScopedEnv {
        fn drop(&mut self) {
            for (name, previous) in self.saved.drain(..).rev() {
                // SAFETY: settings tests serialize process environment changes on ENV_LOCK.
                unsafe {
                    match previous {
                        Some(value) => std::env::set_var(name, value),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
    }

    #[test]
    fn enabled_models_load_and_project_layers_replace_the_whole_list() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let workspace = directory.path().join("project");
        let user = directory.path().join("user");
        write_settings(
            user.join("settings.json"),
            r#"{
                "enabledModels": ["anthropic/*", "openai/gpt-6.1-sol:high"]
            }"#,
        )?;

        let settings = VanoraSettings::load(&workspace, &user);
        assert_eq!(
            settings.enabled_models.as_deref(),
            Some(
                &[
                    "anthropic/*".to_owned(),
                    "openai/gpt-6.1-sol:high".to_owned()
                ][..]
            )
        );

        write_settings(
            workspace.join(".vanora/settings.json"),
            r#"{"enabledModels": ["openrouter/*"]}"#,
        )?;
        let settings = VanoraSettings::load(&workspace, &user);
        assert_eq!(
            settings.enabled_models.as_deref(),
            Some(&["openrouter/*".to_owned()][..])
        );

        write_settings(
            workspace.join(".vanora/settings.json"),
            r#"{"enabledModels": []}"#,
        )?;
        let settings = VanoraSettings::load(&workspace, &user);
        assert_eq!(settings.enabled_models.as_deref(), Some(&[][..]));
        Ok(())
    }

    #[test]
    fn invalid_enabled_models_keep_the_previous_layer() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let workspace = directory.path().join("project");
        let user = directory.path().join("user");
        write_settings(
            user.join("settings.json"),
            r#"{"enabledModels": ["anthropic/*"]}"#,
        )?;
        write_settings(
            workspace.join(".vanora/settings.json"),
            r#"{"enabledModels": ["openai/*", 7]}"#,
        )?;

        let settings = VanoraSettings::load(&workspace, &user);
        assert_eq!(
            settings.enabled_models.as_deref(),
            Some(&["anthropic/*".to_owned()][..])
        );
        Ok(())
    }

    #[test]
    fn agent_retry_and_compaction_limits_load_and_project_values_override_fields() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let workspace = directory.path().join("project");
        let user = directory.path().join("user");
        write_settings(
            user.join("settings.json"),
            r#"{
                "compaction": {
                    "enabled": false,
                    "reserveTokens": 12000,
                    "keepRecentTokens": 8000,
                    "triggerPercent": 90
                },
                "retry": {
                    "enabled": false,
                    "maxRetries": 5,
                    "baseDelayMs": 500,
                    "maxAgentDelayMs": 5000
                }
            }"#,
        )?;
        write_settings(
            workspace.join(".vanora/settings.json"),
            r#"{
                "compaction": {"enabled": true, "triggerPercent": 80},
                "retry": {"maxRetries": 2}
            }"#,
        )?;

        let settings = VanoraSettings::load(&workspace, &user);
        assert!(settings.session_defaults.auto_compaction_enabled);
        assert!(!settings.session_defaults.auto_retry_enabled);
        assert_eq!(settings.session_defaults.compaction_reserve_tokens, 12_000);
        assert_eq!(
            settings.session_defaults.compaction_keep_recent_tokens,
            8_000
        );
        assert_eq!(settings.compaction_trigger_percent, Some(80));
        assert_eq!(settings.session_defaults.retry_max_retries, 2);
        assert_eq!(settings.session_defaults.retry_base_delay_ms, 500);
        assert_eq!(settings.session_defaults.retry_max_agent_delay_ms, 5_000);

        write_settings(
            workspace.join(".vanora/settings.json"),
            r#"{"compaction":{"triggerPercent":null}}"#,
        )?;
        let settings = VanoraSettings::load(&workspace, &user);
        assert_eq!(settings.compaction_trigger_percent, None);
        Ok(())
    }

    #[test]
    fn model_thinking_levels_load_and_project_entries_override_by_key() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let workspace = directory.path().join("project");
        let user = directory.path().join("user");
        write_settings(
            user.join("settings.json"),
            r#"{
                "defaultThinkingLevel": "low",
                "modelThinkingLevels": {
                    "anthropic/claude": "high",
                    "openai/gpt": "minimal"
                }
            }"#,
        )?;
        write_settings(
            workspace.join(".vanora/settings.json"),
            r#"{
                "modelThinkingLevels": {
                    "openai/gpt": "max",
                    "google/gemini": "off"
                }
            }"#,
        )?;

        let settings = VanoraSettings::load(&workspace, &user);
        assert_eq!(
            settings.default_thinking_selection_for_model("anthropic", "claude"),
            Some(ThinkingSelection::Level(ThinkingLevel::High))
        );
        assert_eq!(
            settings.default_thinking_selection_for_model("openai", "gpt"),
            Some(ThinkingSelection::Level(ThinkingLevel::Max))
        );
        assert_eq!(
            settings.default_thinking_selection_for_model("google", "gemini"),
            Some(ThinkingSelection::Off)
        );
        assert_eq!(
            settings.default_thinking_selection_for_model("unknown", "model"),
            Some(ThinkingSelection::Level(ThinkingLevel::Low))
        );
        Ok(())
    }

    #[test]
    fn compaction_model_overrides_merge_by_model_and_field() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let workspace = directory.path().join("project");
        let user = directory.path().join("user");
        write_settings(
            user.join("settings.json"),
            r#"{
                "compaction": {
                    "reserveTokens": 12000,
                    "keepRecentTokens": 8000,
                    "modelOverrides": {
                        "anthropic/claude": {"reserveTokens": 2000}
                    }
                }
            }"#,
        )?;
        write_settings(
            workspace.join(".vanora/settings.json"),
            r#"{
                "compaction": {
                    "modelOverrides": {
                        "anthropic/claude": {"keepRecentTokens": 3000},
                        "openai/gpt": {"reserveTokens": 4000, "keepRecentTokens": 5000}
                    }
                }
            }"#,
        )?;

        let settings = VanoraSettings::load(&workspace, &user);
        assert_eq!(
            settings.compaction_tokens_for_model("anthropic", "claude"),
            (2000, 3000)
        );
        assert_eq!(
            settings.compaction_tokens_for_model("openai", "gpt"),
            (4000, 5000)
        );
        assert_eq!(
            settings.compaction_tokens_for_model("google", "gemini"),
            (12000, 8000)
        );
        let defaults = settings.session_defaults_for_model("anthropic", "claude");
        assert_eq!(defaults.compaction_reserve_tokens, 2000);
        assert_eq!(defaults.compaction_keep_recent_tokens, 3000);
        assert_eq!(
            settings
                .session_defaults_for_model("google", "gemini")
                .compaction_reserve_tokens,
            12000
        );
        Ok(())
    }

    #[test]
    fn session_dir_layers_and_resolves_relative_and_home_paths() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let workspace = directory.path().join("project");
        let user = directory.path().join("user");
        write_settings(
            user.join("settings.json"),
            r#"{"sessionDir":"~/user-sessions"}"#,
        )?;
        write_settings(
            workspace.join(".vanora/settings.json"),
            r#"{"sessionDir":"project-sessions"}"#,
        )?;

        let settings = VanoraSettings::load(&workspace, &user);
        assert_eq!(
            settings.session_dir,
            Some(PathBuf::from("project-sessions"))
        );
        assert_eq!(
            settings.session_store_from(&workspace)?.sessions_dir(),
            workspace.join("project-sessions")
        );

        write_settings(
            workspace.join(".vanora/settings.json"),
            r#"{"sessionDir":" "}"#,
        )?;
        let settings = VanoraSettings::load(&workspace, &user);
        assert_eq!(settings.session_dir, Some(PathBuf::from("~/user-sessions")));
        Ok(())
    }

    #[test]
    fn custom_session_dir_lists_empty_external_writes_and_branches() -> Result<()> {
        use crate::runtime::SessionMetadata;

        let directory = tempfile::tempdir()?;
        let workspace = directory.path().join("project");
        fs::create_dir_all(&workspace)?;
        let custom = directory.path().join("custom-sessions");
        let settings = VanoraSettings {
            session_dir: Some(custom.clone()),
            ..Default::default()
        };
        let store = settings.session_store_from(&workspace)?;
        assert_eq!(store.sessions_dir(), custom);
        assert!(store.list_sessions()?.is_empty());

        let created = store.create(SessionMetadata::new(serde_json::json!({
            "provider": "openai",
            "model": "gpt-4o-mini",
        })))?;
        assert_eq!(store.list_session_ids()?, vec![created.id]);

        let external = SessionStore::from_sessions_dir(custom.clone());
        external.set_display_name(created.id, "External Rename")?;
        let summaries = store.list_sessions()?;
        assert_eq!(summaries.len(), 1);
        assert_eq!(
            summaries[0].display_name.as_deref(),
            Some("External Rename")
        );

        let branch = store.create_branch(created.id, None)?;
        let ids = store.list_session_ids()?;
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&branch.id));
        Ok(())
    }

    #[test]
    fn transport_setting_applies_to_request_options() -> Result<()> {
        let mut options = ProviderRequestOptions {
            transport: Some(PreferredTransport::Sse),
            ..ProviderRequestOptions::default()
        };
        VanoraSettings::default().apply_provider_retry_options(&mut options);
        assert_eq!(options.transport, Some(PreferredTransport::Auto));

        let directory = tempfile::tempdir()?;
        let workspace = directory.path().join("project");
        let user = directory.path().join("user");
        write_settings(
            user.join("settings.json"),
            r#"{"transport":"websocket-cached"}"#,
        )?;
        let settings = VanoraSettings::load(&workspace, &user);
        settings.apply_provider_retry_options(&mut options);
        assert_eq!(options.transport, Some(PreferredTransport::WebsocketCached));
        Ok(())
    }

    #[test]
    fn install_telemetry_read_rejects_a_non_boolean_value() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("settings.json");
        assert_eq!(read_install_telemetry_at(&path)?, None);

        write_settings(path.clone(), r#"{"enableInstallTelemetry":"yes"}"#)?;

        assert!(read_install_telemetry_at(&path).is_err());
        Ok(())
    }

    #[test]
    fn install_telemetry_attribution_follows_the_setting() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut options = ProviderRequestOptions::default();
        VanoraSettings::default().apply_provider_retry_options(&mut options);
        let identity = options.identity.as_ref().expect("an attributed identity");
        assert!(identity.attribution.is_some());

        let disabled = VanoraSettings {
            enable_install_telemetry: false,
            ..VanoraSettings::default()
        };
        let mut options = ProviderRequestOptions::default();
        disabled.apply_provider_retry_options(&mut options);
        assert!(options.identity.is_none());
    }

    #[test]
    fn provider_retry_settings_apply_to_request_options() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let workspace = directory.path().join("project");
        let user = directory.path().join("user");
        write_settings(
            user.join("settings.json"),
            r#"{
                "retry": {
                    "provider": {
                        "maxRetries": 5,
                        "maxRetryDelayMs": 15000,
                        "timeoutMs": 240000
                    }
                }
            }"#,
        )?;

        let settings = VanoraSettings::load(&workspace, &user);
        let mut options = ProviderRequestOptions::default();
        settings.apply_provider_retry_options(&mut options);

        assert_eq!(options.max_retries, Some(5));
        assert_eq!(options.max_retry_delay_ms, Some(15000));
        assert_eq!(options.timeout_ms, Some(240000));
        Ok(())
    }

    #[test]
    fn max_goal_token_budget_requires_a_positive_integer() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let workspace = directory.path().join("project");
        let user = directory.path().join("user");
        write_settings(
            user.join("settings.json"),
            r#"{"maxGoalTokenBudget": 250000}"#,
        )?;
        assert_eq!(
            VanoraSettings::load(&workspace, &user).max_goal_token_budget,
            Some(250000)
        );

        for invalid in ["0", "-1", "\"many\""] {
            write_settings(
                user.join("settings.json"),
                &format!(r#"{{"maxGoalTokenBudget": {invalid}}}"#),
            )?;
            assert_eq!(
                VanoraSettings::load(&workspace, &user).max_goal_token_budget,
                None,
                "{invalid} must be ignored"
            );
        }
        Ok(())
    }

    #[test]
    fn project_values_override_only_the_fields_they_set() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let workspace = directory.path().join("project");
        let user = directory.path().join("user");
        write_settings(
            user.join("settings.json"),
            r#"{
                "defaultProvider": "user-provider",
                "defaultModel": "user-model",
                "defaultThinkingLevel": "high",
                "steeringMode": "all",
                "followUpMode": "one-at-a-time",
                "compaction": {"enabled": false},
                "retry": {"enabled": false},
                "codemode": {"workers": 16}
            }"#,
        )?;
        write_settings(
            workspace.join(".vanora/settings.json"),
            concat!(
                "\u{feff}",
                r#"{
                    "defaultProvider": "project-provider",
                    "defaultThinkingLevel": "off",
                    "steeringMode": "one-at-a-time",
                    "followUpMode": "all",
                    "compaction": {"reserveTokens": 16384},
                    "retry": {"enabled": true},
                    "codemode": {"workers": 1},
                    "workflow": {"workers": 1}
                }"#
            ),
        )?;

        let settings = VanoraSettings::load(&workspace, &user);
        assert_eq!(
            settings.default_provider.as_deref(),
            Some("project-provider")
        );
        assert_eq!(settings.default_model.as_deref(), Some("user-model"));
        assert_eq!(
            settings.default_thinking_level,
            Some(ThinkingSelection::Off)
        );
        assert_eq!(
            settings.session_defaults.steering_mode,
            QueueMode::OneAtATime
        );
        assert_eq!(settings.session_defaults.follow_up_mode, QueueMode::All);
        assert!(!settings.session_defaults.auto_compaction_enabled);
        assert!(settings.session_defaults.auto_retry_enabled);
        // The other projects of a Core use the same worker pools.
        assert_eq!(settings.codemode_workers, Some(16));
        assert_eq!(settings.workflow_workers, None);
        Ok(())
    }

    #[test]
    fn malformed_project_settings_preserve_the_user_layer_and_valid_siblings() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let workspace = directory.path().join("project");
        let user = directory.path().join("user");
        write_settings(
            user.join("settings.json"),
            r#"{
                "defaultProvider": "user-provider",
                "defaultModel": "user-model",
                "defaultThinkingLevel": "max",
                "steeringMode": "all",
                "compaction": {"enabled": false},
                "retry": {"enabled": false}
            }"#,
        )?;
        let project = workspace.join(".vanora/settings.json");
        write_settings(project.clone(), r#"{"steeringMode":"one-at-a-time""#)?;

        let settings = VanoraSettings::load(&workspace, &user);
        assert_eq!(settings.default_model.as_deref(), Some("user-model"));
        assert_eq!(settings.session_defaults.steering_mode, QueueMode::All);
        assert!(!settings.session_defaults.auto_compaction_enabled);

        write_settings(
            project,
            r#"{
                "defaultProvider": " ",
                "defaultModel": false,
                "defaultThinkingLevel": "unsupported-level",
                "steeringMode": "first",
                "followUpMode": "all",
                "compaction": true,
                "retry": {"enabled": "true"}
            }"#,
        )?;

        let settings = VanoraSettings::load(&workspace, &user);
        assert_eq!(settings.default_provider.as_deref(), Some("user-provider"));
        assert_eq!(settings.default_model.as_deref(), Some("user-model"));
        assert_eq!(
            settings.default_thinking_level,
            Some(ThinkingSelection::Level(ThinkingLevel::Max))
        );
        assert_eq!(settings.session_defaults.steering_mode, QueueMode::All);
        assert_eq!(settings.session_defaults.follow_up_mode, QueueMode::All);
        assert!(!settings.session_defaults.auto_compaction_enabled);
        assert!(!settings.session_defaults.auto_retry_enabled);
        Ok(())
    }

    #[test]
    fn oversized_settings_file_preserves_the_user_layer() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let workspace = directory.path().join("project");
        let user = directory.path().join("user");
        write_settings(
            user.join("settings.json"),
            r#"{"defaultModel":"user-model"}"#,
        )?;
        let project = workspace.join(".vanora/settings.json");
        write_settings(project.clone(), r#"{"defaultModel":"project-model"}"#)?;
        File::options()
            .write(true)
            .open(project)?
            .set_len(MAX_SETTINGS_BYTES + 1)?;

        let settings = VanoraSettings::load(&workspace, &user);
        assert_eq!(settings.default_model.as_deref(), Some("user-model"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn project_settings_symlink_target_is_checked() -> Result<()> {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir()?;
        let workspace = directory.path().join("project");
        let user = directory.path().join("user");
        write_settings(
            user.join("settings.json"),
            r#"{"defaultModel":"user-model"}"#,
        )?;
        let outside = directory.path().join("project-other/settings.json");
        write_settings(outside.clone(), r#"{"defaultModel":"outside-model"}"#)?;
        let project = workspace.join(".vanora/settings.json");
        fs::create_dir_all(project.parent().unwrap())?;
        symlink(&outside, &project)?;

        let settings = VanoraSettings::load(&workspace, &user);
        assert_eq!(settings.default_model.as_deref(), Some("user-model"));
        let patch = serde_json::json!({"defaultModel": "patched-model"});
        let save = |path: &Path| {
            patch_user_settings_at(path, &patch, None)?;
            set_settings_value_at(path, "theme", Some(serde_json::json!("light")))
        };
        assert!(save(&project).is_err());
        assert_eq!(
            fs::read_to_string(outside)?,
            r#"{"defaultModel":"outside-model"}"#
        );

        fs::remove_file(&project)?;
        let inside = workspace.join("shared-settings.json");
        write_settings(inside.clone(), r#"{"defaultModel":"project-model"}"#)?;
        symlink(&inside, &project)?;

        let settings = VanoraSettings::load(&workspace, &user);
        assert_eq!(settings.default_model.as_deref(), Some("project-model"));
        // Saving changes the shared file. A new file in place of the link would hide it.
        save(&project)?;
        assert_eq!(fs::read_link(&project)?, inside);
        assert_eq!(
            read_settings_value_at(&inside)?,
            serde_json::json!({"defaultModel": "patched-model", "theme": "light"})
        );
        Ok(())
    }

    // The apps save every settings change as a patch.
    #[test]
    fn a_patch_changes_only_the_members_it_names() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("settings.json");
        let head = "\u{feff}{\n  // Shared by the team.\n  \"theme\":\"dark\", // easy to read\n";
        write_settings(
            path.clone(),
            &format!(
                "{head}  \"defaultModel\": \"old\",\n  \"images\": {{\"autoResize\": true, \"extra\": 1}}\n}}\n"
            ),
        )?;
        let patch = serde_json::json!({
            "defaultModel": null,
            "images": {"autoResize": false},
            "enabledModels": ["work/*"],
        });
        let (revision, values) = patch_user_settings_at(&path, &patch, None)?;
        assert_eq!(
            values,
            serde_json::json!({
                "theme": "dark",
                "images": {"autoResize": false, "extra": 1},
                "enabledModels": ["work/*"],
            })
        );
        assert_eq!(read_settings_value_at(&path)?, values);
        assert_eq!(settings_revision_at(&path)?, revision);
        let saved = fs::read_to_string(&path)?;
        assert!(saved.starts_with(head), "{saved}");

        // A file above the limit could not be read again.
        let patch = serde_json::json!({"theme": "x".repeat(MAX_SETTINGS_BYTES as usize)});
        assert!(patch_user_settings_at(&path, &patch, None).is_err());
        assert_eq!(fs::read_to_string(&path)?, saved);

        for blank in ["", "\u{feff}"] {
            write_settings(path.clone(), blank)?;
            let patch = serde_json::json!({"theme": "light"});
            patch_user_settings_at(&path, &patch, None)?;
            assert_eq!(read_settings_value_at(&path)?, patch);
        }
        Ok(())
    }

    #[test]
    fn persisting_enabled_models_preserves_other_keys_and_formatting() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let workspace = directory.path().join("project");
        let path = directory.path().join("settings.json");
        write_settings(
            path.clone(),
            concat!(
                "{\n",
                "  \"theme\":\"dark\",\n",
                "  \"defaultProvider\":\"work\",\n",
                "  \"defaultModel\":\"team-model\",\n",
                "  \"defaultThinkingLevel\":\"low\",\n",
                "  \"steeringMode\":\"all\",\n",
                "  \"followUpMode\":\"one-at-a-time\",\n",
                "  \"compaction\":{\"enabled\":false,\"reserveTokens\":16384},\n",
                "  \"retry\":{\"enabled\":false,\"provider\":{\"maxRetries\":3,\"maxRetryDelayMs\":60000,\"timeoutMs\":120000}},\n",
                "  \"codemode\":{\"mode\":\"only\",\"inlineBudget\":4096},\n",
                "  \"unknown\":{\"nested\":[1,2,{\"keep\":true}]}\n",
                "}\n",
            ),
        )?;

        persist_enabled_models_at(
            &path,
            &[
                "anthropic/*".to_owned(),
                "openai/gpt-6.1-sol:high".to_owned(),
            ],
        )?;

        let saved = fs::read_to_string(&path)?;
        for preserved in [
            r#""theme":"dark""#,
            r#""defaultProvider":"work""#,
            r#""defaultModel":"team-model""#,
            r#""defaultThinkingLevel":"low""#,
            r#""steeringMode":"all""#,
            r#""followUpMode":"one-at-a-time""#,
            r#""compaction":{"enabled":false,"reserveTokens":16384}"#,
            r#""provider":{"maxRetries":3,"maxRetryDelayMs":60000,"timeoutMs":120000}"#,
            r#""codemode":{"mode":"only","inlineBudget":4096}"#,
            r#""unknown":{"nested":[1,2,{"keep":true}]}"#,
        ] {
            assert!(saved.contains(preserved), "missing {preserved} in {saved}");
        }

        let settings = VanoraSettings::load(&workspace, directory.path());
        assert_eq!(settings.default_provider.as_deref(), Some("work"));
        assert_eq!(settings.default_model.as_deref(), Some("team-model"));
        assert_eq!(
            settings.enabled_models.as_deref(),
            Some(
                &[
                    "anthropic/*".to_owned(),
                    "openai/gpt-6.1-sol:high".to_owned()
                ][..]
            )
        );
        assert_eq!(settings.session_defaults.steering_mode, QueueMode::All);
        assert_eq!(
            settings.session_defaults.follow_up_mode,
            QueueMode::OneAtATime
        );
        assert!(!settings.session_defaults.auto_compaction_enabled);
        assert!(!settings.session_defaults.auto_retry_enabled);
        assert_eq!(settings.session_defaults.codemode_mode, CodeModeMode::Only);
        assert_eq!(settings.session_defaults.codemode_inline_budget, Some(4096));
        assert_eq!(
            settings.provider_retry,
            ProviderRetrySettings {
                max_retries: Some(3),
                max_retry_delay_ms: Some(60000),
                timeout_ms: Some(120000),
            }
        );
        Ok(())
    }

    #[test]
    fn clearing_enabled_models_removes_only_that_key() -> Result<()> {
        let directory = tempfile::tempdir()?;
        for (input, expected) in [
            (
                r#"{"enabledModels":["a"],"theme":"dark"}"#,
                r#"{"theme":"dark"}"#,
            ),
            (
                r#"{"theme":"dark","enabledModels":["a"],"defaultModel":"m"}"#,
                r#"{"theme":"dark","defaultModel":"m"}"#,
            ),
            (
                r#"{"theme":"dark","enabledModels":["a"]}"#,
                r#"{"theme":"dark"}"#,
            ),
            (r#"{"enabledModels":["a"]}"#, "{}"),
            (
                "{\n  \"enabledModels\": [\"a\"],\n  \"theme\": \"dark\"\n}\n",
                "{\n  \"theme\": \"dark\"\n}\n",
            ),
            (
                "{\n  \"theme\": \"dark\",\n  \"enabledModels\": [\"a\"]\n}\n",
                "{\n  \"theme\": \"dark\"\n}\n",
            ),
        ] {
            let path = directory.path().join("settings.json");
            write_settings(path.clone(), input)?;
            clear_enabled_models_at(&path)?;
            assert_eq!(fs::read_to_string(&path)?, expected, "input: {input}");
        }
        let path = directory.path().join("settings.json");
        write_settings(
            path.clone(),
            "{\n  \"theme\": \"dark\",\n  \"transport\": \"websocket\"\n}\n",
        )?;
        persist_preferred_transport_at(&path, None)?;
        assert_eq!(fs::read_to_string(&path)?, "{\n  \"theme\": \"dark\"\n}\n");

        write_settings(
            path.clone(),
            "{\n  \"theme\": \"dark\",\n  \"httpIdleTimeoutMs\": 60000\n}\n",
        )?;
        persist_http_idle_timeout_at(&path, None)?;
        assert_eq!(fs::read_to_string(&path)?, "{\n  \"theme\": \"dark\"\n}\n");
        Ok(())
    }

    #[test]
    fn clearing_missing_enabled_models_does_not_rewrite_the_file() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("settings.json");
        let original = "{\n  \"theme\": \"dark\"\n}\n";
        write_settings(path.clone(), original)?;

        clear_enabled_models_at(&path)?;

        assert_eq!(fs::read_to_string(&path)?, original);
        let missing = directory.path().join("missing/settings.json");
        clear_enabled_models_at(&missing)?;
        assert!(!missing.exists());
        assert!(!missing.parent().unwrap().exists());
        Ok(())
    }

    #[test]
    fn concurrent_settings_edits_preserve_other_keys_and_nested_members() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("settings.json");
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| -> Result<()> {
            let mut writers = Vec::new();
            for index in 0..8 {
                let path = &path;
                let start = &start;
                writers.push(scope.spawn(move || -> Result<()> {
                    start.wait();
                    persist_model_thinking_level_at(
                        path,
                        &format!("example/model-{index}"),
                        Some(ThinkingSelection::Off),
                    )?;
                    set_settings_value_at(path, &format!("pref-{index}"), Some(Value::Bool(true)))
                }));
            }
            for writer in writers {
                writer.join().expect("settings writer")?;
            }
            Ok(())
        })?;
        let settings = read_settings_value_at(&path)?;
        assert_eq!(read_model_thinking_levels_at(&path)?.len(), 8);
        for index in 0..8 {
            assert_eq!(settings[format!("pref-{index}")], true);
        }
        Ok(())
    }

    /// Windows refuses to replace a file while another program has the old or the new one
    /// open, which virus scanners and indexers do for a moment with every file that changes.
    #[cfg(windows)]
    #[test]
    fn settings_are_saved_while_another_program_reads_the_folder() -> Result<()> {
        use std::{
            os::windows::fs::OpenOptionsExt,
            sync::atomic::{AtomicBool, Ordering},
        };
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("settings.json");
        write_settings(path.clone(), "{}")?;
        let saved = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !saved.load(Ordering::Relaxed) {
                    for entry in fs::read_dir(directory.path())
                        .into_iter()
                        .flatten()
                        .flatten()
                    {
                        // Opening a temporary file fails when a save has just renamed it.
                        if let Ok(mut file) = File::options()
                            .read(true)
                            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                            .open(entry.path())
                        {
                            let _ = file.read_to_end(&mut Vec::new());
                        }
                    }
                }
            });
            // A single save can fall between two reads, so save often enough to meet several.
            let result = (1..=50)
                .try_for_each(|count| set_settings_value_at(&path, "count", Some(count.into())));
            saved.store(true, Ordering::Relaxed);
            result
        })?;
        assert_eq!(read_settings_value_at(&path)?["count"], 50);
        Ok(())
    }

    #[test]
    fn malformed_settings_are_reported_and_left_untouched() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("settings.json");
        for original in [
            r#"{"theme":"dark","enabledModels":["a""#,
            r#"["not","an","object"]"#,
            "",
        ] {
            write_settings(path.clone(), original)?;

            assert!(
                persist_enabled_models_at(&path, &["new/*".to_owned()]).is_err(),
                "malformed settings must be rejected"
            );
            assert_eq!(fs::read_to_string(&path)?, original);

            assert!(
                clear_enabled_models_at(&path).is_err(),
                "malformed settings must be rejected"
            );
            assert_eq!(fs::read_to_string(&path)?, original);
        }

        let original =
            "{\n  \"warnings\": {\"anthropicExtraUsage\": true},\n\"theme\": \"dark\",\n";
        write_settings(path.clone(), original)?;
        assert!(
            persist_anthropic_extra_usage_warning_at(&path, Some(false)).is_err(),
            "malformed settings must be rejected"
        );
        assert_eq!(fs::read_to_string(&path)?, original);
        Ok(())
    }

    #[test]
    fn persisting_enabled_models_creates_missing_parent_directories() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("nested/user/settings.json");

        persist_enabled_models_at(&path, &["anthropic/*".to_owned()])?;

        assert_eq!(
            fs::read_to_string(&path)?,
            "{\n  \"enabledModels\": [\"anthropic/*\"]\n}\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(path.parent().unwrap())?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }
        Ok(())
    }

    #[test]
    fn persisting_enabled_models_preserves_a_byte_order_mark() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("settings.json");
        write_settings(path.clone(), concat!("\u{feff}", r#"{"theme":"dark"}"#))?;

        persist_enabled_models_at(&path, &["anthropic/*".to_owned()])?;

        assert_eq!(
            fs::read_to_string(&path)?,
            concat!(
                "\u{feff}",
                r#"{"theme":"dark", "enabledModels": ["anthropic/*"]}"#
            )
        );
        Ok(())
    }

    #[test]
    fn persisting_model_thinking_levels_preserves_other_keys_and_formatting() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let workspace = directory.path().join("project");
        let path = directory.path().join("settings.json");
        write_settings(
            path.clone(),
            concat!(
                "{\n",
                "  \"theme\":\"dark\",\n",
                "  \"modelThinkingLevels\":{\"anthropic/claude\":\"low\"},\n",
                "  \"unknown\":{\"nested\":[1,2,{\"keep\":true}]}\n",
                "}\n",
            ),
        )?;

        persist_model_thinking_level_at(
            &path,
            "openai/gpt",
            Some(ThinkingSelection::Level(ThinkingLevel::High)),
        )?;

        let saved = fs::read_to_string(&path)?;
        for preserved in [
            r#""theme":"dark""#,
            r#""modelThinkingLevels":{"anthropic/claude":"low","openai/gpt":"high"}"#,
            r#""unknown":{"nested":[1,2,{"keep":true}]}"#,
        ] {
            assert!(saved.contains(preserved), "missing {preserved} in {saved}");
        }

        let settings = VanoraSettings::load(&workspace, directory.path());
        assert_eq!(
            settings.default_thinking_selection_for_model("openai", "gpt"),
            Some(ThinkingSelection::Level(ThinkingLevel::High))
        );
        Ok(())
    }

    // A saved selection that the catalog no longer offers must not stay in the
    // file, or every start resolves it again.
    #[test]
    fn stale_saved_model_selections_are_rewritten_in_place() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("settings.json");
        write_settings(
            path.clone(),
            r#"{
  "theme": "dark",
  "defaultModel": "openai/removed-model",
  "modelThinkingLevels": {"openai/removed-model": "high", "openai/current-model": "low"},
  "compaction": {"modelOverrides": {"openai/removed-model": {"reserveTokens": 1024}}},
  "subagents": {
    "model": {"model": "removed-model"},
    "roles": {"worker": {"model": "openai/current-model"}}
  }
}"#,
        )?;

        let repaired = repair_saved_model_references_at(
            &path,
            &[("openai", "current-model")],
            ("openai", "current-model"),
        )?;

        assert_eq!(
            repaired,
            vec![
                (
                    "openai/removed-model".to_owned(),
                    "openai/current-model".to_owned()
                ),
                (
                    "openai/removed-model".to_owned(),
                    "openai/current-model".to_owned()
                ),
                (
                    "openai/removed-model".to_owned(),
                    "openai/current-model".to_owned()
                ),
                (
                    "removed-model".to_owned(),
                    "openai/current-model".to_owned()
                ),
            ]
        );
        let saved: Value = serde_json::from_str(&fs::read_to_string(&path)?)?;
        assert_eq!(saved["defaultModel"], "openai/current-model");
        assert_eq!(saved["theme"], "dark");
        assert_eq!(saved["modelThinkingLevels"]["openai/current-model"], "low");
        assert_eq!(
            saved["modelThinkingLevels"]["openai/removed-model"],
            Value::Null
        );
        assert_eq!(
            saved["compaction"]["modelOverrides"]["openai/current-model"]["reserveTokens"],
            1024
        );
        assert_eq!(saved["subagents"]["model"]["model"], "openai/current-model");
        assert_eq!(
            saved["subagents"]["roles"]["worker"]["model"],
            "openai/current-model"
        );

        // A resolvable selection is left untouched.
        let again = repair_saved_model_references_at(
            &path,
            &[("openai", "current-model")],
            ("openai", "current-model"),
        )?;
        assert!(again.is_empty());
        Ok(())
    }

    #[test]
    fn model_thinking_level_writes_refuse_the_provider_default() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("settings.json");
        let original = r#"{"theme":"dark"}"#;
        write_settings(path.clone(), original)?;

        assert!(
            persist_model_thinking_level_at(
                &path,
                "anthropic/claude",
                Some(ThinkingSelection::Unspecified),
            )
            .is_err(),
            "the provider default is not a per-model override"
        );
        assert_eq!(fs::read_to_string(&path)?, original);
        Ok(())
    }

    #[test]
    fn environment_limits_accept_positive_overrides_and_keep_defaults_otherwise() {
        let lookup = |key: &str| (key == "VANORA_TEST_LIMIT").then(|| "42".to_owned());
        assert_eq!(environment_limit_from(lookup, "VANORA_TEST_LIMIT", 7), 42);
        assert_eq!(
            environment_limit_from(|_: &str| Some(" 42 ".to_owned()), "VANORA_TEST_LIMIT", 7),
            42
        );
        assert_eq!(
            environment_limit_from(|_: &str| None, "VANORA_TEST_LIMIT", 7),
            7
        );
        for invalid in ["", "0", "00", "-1", "1.5", "many"] {
            assert_eq!(
                environment_limit_from(|_: &str| Some(invalid.to_owned()), "VANORA_TEST_LIMIT", 7),
                7,
                "invalid value: {invalid:?}"
            );
        }
    }

    #[test]
    fn user_settings_path_uses_the_home_directory() -> Result<()> {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut env = ScopedEnv::new();
        env.remove("VANORA_AGENT_DIR");
        let home = tempfile::tempdir()?;
        env.set("HOME", home.path());
        env.set("USERPROFILE", home.path());

        assert_eq!(
            user_settings_path()?,
            home.path().join(".vanora/settings.json")
        );

        env.remove("HOME");
        env.remove("USERPROFILE");
        assert!(user_settings_path().is_err());
        Ok(())
    }

    /// `VanoraSettings::load` configures the process-wide client timeout, so the
    /// tests that load settings hold this lock and the global assertion stays
    /// deterministic within this binary.
    static HTTP_IDLE_TIMEOUT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lock_http_idle_timeout() -> std::sync::MutexGuard<'static, ()> {
        HTTP_IDLE_TIMEOUT_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[test]
    fn http_idle_timeout_parses_numbers_strings_and_disabled() -> Result<()> {
        let _guard = lock_http_idle_timeout();
        let directory = tempfile::tempdir()?;
        let user = directory.path().join("user");
        for (raw, expected) in [
            ("30000", 30_000),
            ("1500.9", 1_500),
            ("\"60000\"", 60_000),
            ("\" 90000 \"", 90_000),
            ("\"disabled\"", 0),
            ("\"DISABLED\"", 0),
        ] {
            write_settings(
                user.join("settings.json"),
                &format!(r#"{{"httpIdleTimeoutMs":{raw}}}"#),
            )?;
            let settings = VanoraSettings::load(directory.path(), &user);
            assert_eq!(settings.http_idle_timeout_ms, expected, "raw: {raw}");
        }
        Ok(())
    }

    #[test]
    fn anthropic_extra_usage_warning_defaults_true_and_parses_booleans() -> Result<()> {
        let _guard = lock_http_idle_timeout();
        let directory = tempfile::tempdir()?;
        let user = directory.path().join("user");

        for (raw, expected) in [("true", true), ("false", false)] {
            write_settings(
                user.join("settings.json"),
                &format!(r#"{{"warnings":{{"anthropicExtraUsage":{raw}}}}}"#),
            )?;
            let settings = VanoraSettings::load(directory.path(), &user);
            assert_eq!(
                settings.anthropic_extra_usage_warning, expected,
                "raw: {raw}"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod subagent_settings_tests {
    use super::*;
    use anyhow::Result;
    use std::fs;

    fn write(path: PathBuf, source: &str) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, source)?;
        Ok(())
    }

    #[test]
    fn subagent_models_load_with_project_overrides() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let workspace = directory.path().join("project");
        let user = directory.path().join("user");
        write(
            user.join("settings.json"),
            r#"{
                "subagents": {
                    "model": "user/global",
                    "stallNoticeMinutes": 5,
                    "retentionDays": 30,
                    "roles": {
                        "worker": {"model": "user/worker"},
                        "reviewer": {"model": "user/reviewer"}
                    }
                }
            }"#,
        )?;
        write(
            workspace.join(".vanora/settings.json"),
            r#"{"subagents":{
                "promptIntegration": false,
                "retentionDays": 1,
                "roles":{"worker":{"model":"project/worker"}}
            }}"#,
        )?;

        let settings = VanoraSettings::load(&workspace, &user);
        // A project does not decide how long other projects keep their
        // worktrees.
        assert_eq!(
            settings.subagent_lifecycle,
            crate::runtime::SubagentLifecycle {
                prompt_integration: false,
                stall_notice_minutes: 5,
                retention_days: 30,
            }
        );
        assert_eq!(
            settings.subagents.model,
            Some(SubagentRoleModel {
                model: "user/global".to_owned(),
                source: SubagentModelSource::User,
            })
        );
        assert_eq!(
            settings.subagents.roles["worker"],
            SubagentRoleModel {
                model: "project/worker".to_owned(),
                source: SubagentModelSource::Project,
            }
        );
        assert_eq!(
            settings.subagents.roles["reviewer"],
            SubagentRoleModel {
                model: "user/reviewer".to_owned(),
                source: SubagentModelSource::User,
            }
        );
        Ok(())
    }

    #[test]
    fn settings_patch_nested_null_removes_missing_parent_entries() -> Result<()> {
        let mut target = Map::new();
        let patch = serde_json::json!({"subagents":{"roles":{"worker":{"model":null}}}});
        merge_settings_patch(&mut target, patch.as_object().unwrap())?;
        assert!(
            target.is_empty(),
            "nested null must not leave empty objects"
        );

        let mut target = serde_json::json!({
            "subagents": {
                "roles": {
                    "worker": {"model": "openai/x", "extra": true}
                }
            }
        })
        .as_object()
        .unwrap()
        .clone();
        let patch = serde_json::json!({"subagents":{"roles":{"worker":{"model":null}}}});
        merge_settings_patch(&mut target, patch.as_object().unwrap())?;
        assert_eq!(
            target["subagents"]["roles"]["worker"],
            serde_json::json!({"extra": true})
        );
        let patch = serde_json::json!({"subagents":{"roles":{"worker":{"extra":null}}}});
        merge_settings_patch(&mut target, patch.as_object().unwrap())?;
        assert!(target.is_empty());
        Ok(())
    }

    #[test]
    fn saving_and_clearing_a_role_model_preserves_other_settings() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("settings.json");
        write(
            path.clone(),
            r#"{"theme":"light","subagents":{"model":"inherit","roles":{
                "explorer":{"model":"openai/old","extra":true},
                "worker":{"model":"openai/worker"}
            }}}"#,
        )?;
        persist_subagent_role_model_at(&path, "explorer", Some("openai/new"))?;
        persist_subagent_role_model_at(&path, "explorer", None)?;
        let stored = read_settings_value_at(&path)?;
        assert_eq!(stored["theme"], "light");
        assert_eq!(stored["subagents"]["model"], "inherit");
        assert_eq!(
            stored["subagents"]["roles"]["explorer"],
            serde_json::json!({"extra": true})
        );
        assert_eq!(
            stored["subagents"]["roles"]["worker"]["model"],
            "openai/worker"
        );
        Ok(())
    }
}
