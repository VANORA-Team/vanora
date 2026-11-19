//! Shared runtime for the Vanora command-line application.

mod agent;
pub mod classifier;
mod classifier_cloudflare_system_one;
mod classifier_llama_cpp;
mod classifier_openai_decisions;
mod classifier_transport;
mod classifier_typesafe;
mod codemode;
mod codemode_declarations;
mod context_files;
pub mod durable_agent;
mod export_html;
pub mod goal;
pub mod images;
pub mod interaction;
mod lsp;
mod mcp;
mod model;
pub mod model_catalog;
mod model_config;
mod model_scope;
pub mod notification;
pub mod permissions;
pub mod pi_events;
pub mod plugins;
mod prompt_templates;
mod provider;
mod sandbox;
mod session_history;
mod settings;
mod skills;
pub mod subagent_request;
pub mod subagent_runtime;
mod subagent_workspace;
pub mod subagents;
pub mod todo;
mod tool_command;
mod tool_fs;
mod tool_image;
mod tool_sampling;
pub mod tools;

use std::collections::{HashMap, HashSet, VecDeque};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{fmt, str::FromStr};
use tokio::sync::watch;

use crate::permissions::{
    Boundary, PermissionCall, PermissionContext, PermissionPolicy, PermissionPreset,
    PermissionRules, PlanState, RuleAction, SandboxMode, SessionPermissions, decide,
};
use crate::sandbox::{SandboxCommandExecutor, SandboxExecutorConfig};
use crate::subagent_runtime::BackgroundSubagentManager;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use classifier::{
    ClassifierAnswer, ClassifierApi, ClassifierBoolCriteria, ClassifierChoiceQuestion,
    ClassifierCompat, ClassifierContext, ClassifierCost, ClassifierCostTier, ClassifierFuture,
    ClassifierImage, ClassifierImageInput, ClassifierInputModality, ClassifierModel,
    ClassifierOptions, ClassifierOrderedMap, ClassifierPayloadHook, ClassifierPayloadHookFuture,
    ClassifierProvider, ClassifierQuestion, ClassifierResponseHook, ClassifierResponseHookFuture,
    ClassifierResult, ClassifierScoreQuestion, ClassifierStopReason, ClassifierUsage,
    ClassifierUsageCost,
};
pub use export_html::{export_saved_session_html, write_session_html};
pub use goal::{Goal, GoalState, GoalStatus};
pub use interaction::{
    InteractionClient, InteractionEvent, InteractionIdAllocator, InteractionKind,
    InteractionReceiver, InteractionRequest, InteractionResponse, PermissionDecision, PlanDecision,
};
pub use mcp::{McpAuthConfig, McpConfig, McpServerConfig, McpToolExposure};
pub use model::{ImageContent, RawImageContent};
pub use model_catalog::{
    ModelCapabilities, ModelCost, ModelCostTier, ModelImageInputLimits, ModelImageResizeOptions,
    ModelInputLimits, ModelRecord, PromptCacheLifetimes, classifier_models, find_classifier_model,
    find_image_model, find_static_model, image_models, replace_dynamic_provider_classifier_models,
    replace_dynamic_provider_image_models, replace_dynamic_provider_models, static_image_models,
    static_models,
};
pub use model_config::{
    MODEL_CATALOG_REFRESH_TIMEOUT_MS, ModelConfig, refresh_provider_model_catalog,
    refresh_provider_model_catalog_with_timeout, strip_json_comments,
};
pub use model_scope::{
    ModelScopeDiagnostic, ModelScopeDiagnosticCode, ResolvedModelScope, ScopedModel,
    resolve_model_scope,
};
pub use notification::{
    TaskCompletionNotification, TaskCompletionNotificationMode, TaskCompletionOutcome,
    notify_task_completion, task_completion_notification,
};
pub use prompt_templates::{PromptTemplateCommand, PromptTemplateScope, PromptTemplates};
pub use provider::login::{
    LoginAuthType, LoginCredentialStatus, LoginInfoLink, LoginInteraction, LoginNotice,
    LoginOptions, LoginOutcome, LoginPrompt, LoginPromptOption, LoginProviderInfo,
    authenticated_provider_ids, login_auth_types, login_provider_models, login_provider_name,
    login_providers, match_login_provider, perform_login, remove_provider_credential,
};
pub use provider::{
    BedrockThinkingDisplay, CacheRetention, ClientAttribution, ClientIdentity,
    ConfiguredProviderModels, DeferredFetchOptions, DeferredOptions, DeferredWindow,
    GoogleThinkingLevel, GoogleThinkingOptions, MistralPromptMode, MistralReasoningEffort,
    OnPayloadHook, OnPayloadHookFuture, OnProviderStreamEventHook, OnResponseHook,
    PiCredentialAuth, PreferredTransport, ProviderApi, ProviderBodySender, ProviderCallContext,
    ProviderEnv, ProviderHeaders, ProviderHookFuture, ProviderHttpMethod, ProviderHttpRequest,
    ProviderHttpResponse, ProviderKind, ProviderRequestOptions, ProviderResponse,
    ProviderResponseBody, ProviderSpec, ProviderTransport, ProviderTransportError,
    RadiusGatewayConfig, RadiusGatewayModel, ResolvedProviderAuth, SamplingParams, SecretString,
    SimpleStreamOptions, StandardUserAgent, StreamOptions, ThinkingBudgets, ThinkingLevel,
    ToolChoice, UserAgentMode, all_providers, apply_configured_model_auth, configured_chat_models,
    configured_chat_models_with_config, fetch_radius_gateway_config,
    load_legacy_radius_gateway_config, radius_gateway_models, radius_models_store_entry,
    resolve_pi_credential_auth_for_gateway, resolve_pi_credential_token,
    resolve_pi_credential_token_for_gateway, resolve_provider_auth, select_configured_chat_model,
};
pub use session_history::{SessionHistoryPage, session_history_page};
pub use settings::{
    CompactionModelOverride, ProviderRetrySettings, VanoraSettings, clear_enabled_models,
    clear_enabled_models_at, persist_enabled_models, persist_enabled_models_at, user_settings_path,
};
pub use skills::{Skill, SkillCatalog};
pub use subagent_request::{
    ParsedSubagentInvocation, SubagentInvocation, SubagentTask, parse_subagent_invocation,
};
pub use subagent_runtime::{
    MAX_ACTIVE_BACKGROUND_SUBAGENT_TASKS, MAX_BACKGROUND_SUBAGENT_TASKS, MAX_PARALLEL_SUBAGENTS,
    MAX_SUBAGENT_TASKS, SubagentExecutionResult, execute_subagent_invocation,
};
pub use subagents::{AgentScope, SubagentDefinition, discover_agents};
pub use todo::{TodoItem, TodoState, TodoStatus};
pub use tool_command::{
    LocalToolCommandExecutor, ToolCommandExecutor, ToolCommandFuture, ToolCommandOutput,
    ToolCommandOutputCallback, ToolCommandRequest, ToolCommandSessionSnapshot,
    ToolCommandSessionStart, ToolCommandSessionStatus,
};
pub use tool_fs::{
    LocalToolFileSystem, ToolDirectoryEntry, ToolFileSystem, ToolFileSystemFuture, ToolPath,
    ToolReadFile, ToolWalkEntry, ToolWalkResult, ToolWorkspace,
};
pub(crate) use tool_sampling::{ConstrainedSampling, StrictSampling, make_strict_json_schema};
pub use vanora_session::{
    BRANCH_SUMMARY_ENTRY_KIND, BranchSummaryData, COMPACTION_ENTRY_KIND, CompactionEntryData,
    EntryId, SessionEntry, SessionEntryLabel, SessionError, SessionId, SessionMetadata,
    SessionSnapshot, SessionStore,
};

/// Parse bounded Pi-style RPC image content while retaining the original
/// source bytes until the active model's image limits are available.
pub fn parse_image_contents(values: &[Value]) -> Result<Vec<RawImageContent>> {
    const MAX_IMAGES: usize = 16;
    const MAX_SOURCE_BYTES: usize = 16 * 1024 * 1024;
    const MAX_NORMALIZED_BASE64_BYTES: usize = 16 * 1024 * 1024;
    const MAX_SINGLE_BASE64_BYTES: usize = MAX_SOURCE_BYTES.div_ceil(3) * 4;
    // Separate base64 strings can each carry up to two padding bytes, so the
    // sum may exceed the encoding length of one concatenated byte sequence.
    const MAX_TOTAL_BASE64_BYTES: usize = MAX_SINGLE_BASE64_BYTES + MAX_IMAGES * 4;

    use base64::{Engine as _, engine::general_purpose::STANDARD};

    if values.len() > MAX_IMAGES {
        anyhow::bail!("image input exceeds the limit of {MAX_IMAGES} images");
    }

    let mut total_encoded_bytes = 0usize;
    let mut encoded_images = Vec::with_capacity(values.len());
    for (index, value) in values.iter().enumerate() {
        if value.get("type").and_then(Value::as_str) != Some("image") {
            anyhow::bail!("image input {index} must have type `image`");
        }
        let mime_type = value
            .get("mimeType")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("image input {index} must include a string mimeType"))?;
        if !mime_type.starts_with("image/") || mime_type.len() > 64 {
            anyhow::bail!("image input {index} has invalid MIME type {mime_type:?}");
        }
        let encoded = value.get("data").and_then(Value::as_str).ok_or_else(|| {
            anyhow::anyhow!("image input {index} must include string base64 data")
        })?;
        if encoded.is_empty() {
            anyhow::bail!("image input {index} has empty base64 data");
        }
        if encoded.len() > MAX_SINGLE_BASE64_BYTES {
            anyhow::bail!("image input {index} exceeds the 16 MiB decoded source limit");
        }
        total_encoded_bytes = total_encoded_bytes.saturating_add(encoded.len());
        if total_encoded_bytes > MAX_TOTAL_BASE64_BYTES {
            anyhow::bail!("image inputs exceed the 16 MiB combined decoded source limit");
        }
        encoded_images.push((mime_type, encoded));
    }

    let mut total_source_bytes = 0usize;
    let mut images = Vec::with_capacity(encoded_images.len());
    for (index, (mime_type, encoded)) in encoded_images.into_iter().enumerate() {
        let decoded = STANDARD
            .decode(encoded)
            .with_context(|| format!("image input {index} contains invalid base64 data"))?;
        if decoded.len() > MAX_SOURCE_BYTES {
            anyhow::bail!("image input {index} exceeds the 16 MiB decoded source limit");
        }
        total_source_bytes = total_source_bytes.saturating_add(decoded.len());
        if total_source_bytes > MAX_SOURCE_BYTES {
            anyhow::bail!("image inputs exceed the 16 MiB combined decoded source limit");
        }

        let image = RawImageContent::from_image_bytes(&decoded)
            .with_context(|| format!("validate image input {index}"))?;
        if mime_type != image.mime_type() {
            anyhow::bail!(
                "image input {index} declares MIME type {mime_type:?}, but its bytes are {:?}",
                image.mime_type()
            );
        }
        images.push(image);
    }
    for image in &mut images {
        image.limit_normalized_base64_group(MAX_NORMALIZED_BASE64_BYTES);
    }
    Ok(images)
}

async fn normalize_raw_images_for_model(
    images: Vec<RawImageContent>,
    image_resize: Option<ModelImageResizeOptions>,
) -> Result<Vec<ImageContent>> {
    if images.is_empty() {
        return Ok(Vec::new());
    }
    tokio::task::spawn_blocking(move || model::normalize_raw_images(&images, image_resize.as_ref()))
        .await
        .context("image normalization task failed")?
}

/// Where a new session branch should end relative to a selected entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionForkPosition {
    Before,
    At,
}

/// Result of forking a persisted session at a conversation entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionForkResult {
    pub session_id: SessionId,
    pub selected_text: Option<String>,
    pub selected_images: Vec<ImageContent>,
}

/// Options for navigating within a session tree.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NavigateTreeOptions {
    /// Summarize the abandoned path before switching leaves.
    #[serde(default)]
    pub summarize: bool,
    /// Additional focus, or a replacement prompt when `replace_instructions`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_instructions: Option<String>,
    /// Replace the built-in summary instructions instead of appending to them.
    #[serde(default)]
    pub replace_instructions: bool,
    /// Label applied to the summary entry, or to the target without a summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Outcome of navigating within a session tree.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NavigateTreeResult {
    /// Text that should be placed in the editor when the target is a user
    /// message. Navigating to a user message installs its parent as the leaf.
    pub editor_text: Option<String>,
    /// The persisted branch summary, when one was generated.
    pub summary_entry: Option<SessionEntry>,
}

/// Whether a prompt submitted during an active run should interrupt at the
/// next steering boundary or wait until the current work is complete.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptBehavior {
    Steer,
    FollowUp,
}

/// Result of dispatching a prompt through an agent session.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptDisposition {
    Started,
    Queued,
    Handled,
}

/// Result of adding input to a running session's queue.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QueuedInputDisposition {
    Queued,
    Handled,
}

/// Number of queued messages drained at each steering or follow-up boundary.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum QueueMode {
    All,
    #[default]
    OneAtATime,
}

/// How CodeMode presents callable tools to the model.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CodeModeMode {
    /// Keep direct declarations and list only tools without direct exposure.
    #[default]
    On,
    /// Hide direct declarations and list every callable tool in the CodeMode description.
    Only,
}

/// Pi's default maximum automatic retry attempts after a failed request.
pub(crate) const DEFAULT_RETRY_MAX_RETRIES: u32 = 3;
/// Pi's default exponential backoff base delay for automatic retries.
pub(crate) const DEFAULT_RETRY_BASE_DELAY_MS: u64 = 2_000;
/// Pi's default cap for automatic retry delays.
pub(crate) const DEFAULT_RETRY_MAX_AGENT_DELAY_MS: u64 = 60_000;
/// Pi's default tokens reserved below the model context window.
pub(crate) const DEFAULT_COMPACTION_RESERVE_TOKENS: u64 = 16_384;
/// Pi's default approximate recent-token tail retained after compaction.
pub(crate) const DEFAULT_COMPACTION_KEEP_RECENT_TOKENS: u64 = 20_000;

/// Runtime defaults recorded when a conversation starts.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionDefaults {
    pub steering_mode: QueueMode,
    pub follow_up_mode: QueueMode,
    pub auto_compaction_enabled: bool,
    pub auto_retry_enabled: bool,
    #[serde(default)]
    pub codemode_mode: CodeModeMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codemode_inline_budget: Option<usize>,
    /// Maximum automatic retries after a failed request. Pi's schema accepts
    /// arbitrary numbers; Vanora accepts non-negative safe integers.
    #[serde(default = "default_retry_max_retries")]
    pub retry_max_retries: u32,
    /// Exponential backoff base delay for automatic retries.
    #[serde(default = "default_retry_base_delay_ms")]
    pub retry_base_delay_ms: u64,
    /// Cap for each automatic retry delay.
    #[serde(default = "default_retry_max_agent_delay_ms")]
    pub retry_max_agent_delay_ms: u64,
    /// Tokens reserved below the model context window before auto-compaction.
    /// Used directly, without Vanora's former half-window clamp.
    #[serde(default = "default_compaction_reserve_tokens")]
    pub compaction_reserve_tokens: u64,
    /// Approximate recent-token tail retained after compaction. Used directly,
    /// without Vanora's former half-window clamp.
    #[serde(default = "default_compaction_keep_recent_tokens")]
    pub compaction_keep_recent_tokens: u64,
}

const fn default_retry_max_retries() -> u32 {
    DEFAULT_RETRY_MAX_RETRIES
}

const fn default_retry_base_delay_ms() -> u64 {
    DEFAULT_RETRY_BASE_DELAY_MS
}

const fn default_retry_max_agent_delay_ms() -> u64 {
    DEFAULT_RETRY_MAX_AGENT_DELAY_MS
}

const fn default_compaction_reserve_tokens() -> u64 {
    DEFAULT_COMPACTION_RESERVE_TOKENS
}

const fn default_compaction_keep_recent_tokens() -> u64 {
    DEFAULT_COMPACTION_KEEP_RECENT_TOKENS
}

impl Default for SessionDefaults {
    fn default() -> Self {
        Self {
            steering_mode: QueueMode::OneAtATime,
            follow_up_mode: QueueMode::OneAtATime,
            auto_compaction_enabled: true,
            auto_retry_enabled: true,
            codemode_mode: CodeModeMode::On,
            codemode_inline_budget: None,
            retry_max_retries: DEFAULT_RETRY_MAX_RETRIES,
            retry_base_delay_ms: DEFAULT_RETRY_BASE_DELAY_MS,
            retry_max_agent_delay_ms: DEFAULT_RETRY_MAX_AGENT_DELAY_MS,
            compaction_reserve_tokens: DEFAULT_COMPACTION_RESERVE_TOKENS,
            compaction_keep_recent_tokens: DEFAULT_COMPACTION_KEEP_RECENT_TOKENS,
        }
    }
}

/// Current queue contents and lifecycle state for an agent session.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct AgentQueueSnapshot {
    /// Whether the session owns an active prompt or manual compaction.
    pub running: bool,
    /// Whether a prepared prompt is in its agent lifecycle through settlement.
    #[serde(default)]
    pub streaming: bool,
    pub steering: Vec<String>,
    pub follow_up: Vec<String>,
    pub steering_mode: QueueMode,
    pub follow_up_mode: QueueMode,
}

/// Current queue counts, modes, and running state for an agent session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AgentQueueStatus {
    /// Whether the session owns an active prompt or manual compaction.
    pub running: bool,
    pub steering_count: usize,
    pub follow_up_count: usize,
    pub steering_mode: QueueMode,
    pub follow_up_mode: QueueMode,
}

/// Messages removed from both pending queues.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct ClearedQueue {
    pub steering: Vec<String>,
    pub follow_up: Vec<String>,
}

#[derive(Default)]
struct PendingQueue {
    run: QueueRunState,
    steering: VecDeque<Arc<QueuedInput>>,
    follow_up: VecDeque<Arc<QueuedInput>>,
    steering_mode: QueueMode,
    follow_up_mode: QueueMode,
    cancellation: Option<CancellationToken>,
}

impl PendingQueue {
    fn inputs(&self, behavior: PromptBehavior) -> &VecDeque<Arc<QueuedInput>> {
        match behavior {
            PromptBehavior::Steer => &self.steering,
            PromptBehavior::FollowUp => &self.follow_up,
        }
    }

    fn inputs_mut(&mut self, behavior: PromptBehavior) -> &mut VecDeque<Arc<QueuedInput>> {
        match behavior {
            PromptBehavior::Steer => &mut self.steering,
            PromptBehavior::FollowUp => &mut self.follow_up,
        }
    }
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum QueueRunState {
    #[default]
    Idle,
    PreparingPrompt,
    Prompt,
    SettlingPrompt,
    Compaction,
}

impl QueueRunState {
    fn accepts_queued_prompt(self) -> bool {
        matches!(
            self,
            Self::PreparingPrompt | Self::Prompt | Self::Compaction
        )
    }
}

struct QueueController {
    state: Mutex<PendingQueue>,
    updates: watch::Sender<AgentQueueSnapshot>,
    prompt_resources: Mutex<PromptResources>,
    plugins: Mutex<Option<Arc<plugins::PluginManager>>>,
    plugin_context: Mutex<Option<PluginCommandContext>>,
}

#[derive(Clone)]
struct PluginCommandContext {
    plugins: Arc<plugins::PluginManager>,
    cwd: PathBuf,
    session_id: String,
    actions: Option<Arc<plugins::PluginActions>>,
}

#[derive(Clone, Default)]
struct PromptResources {
    templates: Arc<PromptTemplates>,
    skills: Arc<SkillCatalog>,
}

/// Cloneable controls for steering a session while its owner is running a
/// prompt. The conversation itself remains owned by `AgentSession`.
#[derive(Clone)]
pub struct AgentQueueHandle(Arc<QueueController>);

enum QueuedInput {
    Prepared(model::UserInput),
    Raw {
        text: String,
        images: Vec<RawImageContent>,
    },
    PluginCommand {
        name: String,
        args: String,
    },
}

impl QueuedInput {
    fn raw(text: String, images: Vec<RawImageContent>) -> Self {
        if images.is_empty() {
            Self::Prepared(model::UserInput::text(text))
        } else {
            Self::Raw { text, images }
        }
    }

    fn text(&self) -> &str {
        match self {
            Self::Prepared(input) => &input.text,
            Self::Raw { text, .. } => text,
            Self::PluginCommand { name, .. } => name,
        }
    }

    fn prepare(&self, image_resize: Option<&ModelImageResizeOptions>) -> model::UserInput {
        match self {
            Self::Prepared(input) => input.clone(),
            Self::Raw { text, images } => {
                model::prepare_queued_input(text.clone(), images, image_resize)
            }
            Self::PluginCommand { name, args } => {
                model::UserInput::text(format!("/{name} {args}").trim_end().to_owned())
            }
        }
    }
}

fn queue_lock(mutex: &Mutex<PendingQueue>) -> MutexGuard<'_, PendingQueue> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn queue_status(state: &PendingQueue) -> AgentQueueStatus {
    AgentQueueStatus {
        running: state.run != QueueRunState::Idle,
        steering_count: state.steering.len(),
        follow_up_count: state.follow_up.len(),
        steering_mode: state.steering_mode,
        follow_up_mode: state.follow_up_mode,
    }
}

fn queue_snapshot(state: &PendingQueue) -> AgentQueueSnapshot {
    let status = queue_status(state);
    AgentQueueSnapshot {
        running: status.running,
        streaming: matches!(
            state.run,
            QueueRunState::Prompt | QueueRunState::SettlingPrompt
        ),
        steering: state
            .steering
            .iter()
            .map(|input| input.text().to_owned())
            .collect(),
        follow_up: state
            .follow_up
            .iter()
            .map(|input| input.text().to_owned())
            .collect(),
        steering_mode: status.steering_mode,
        follow_up_mode: status.follow_up_mode,
    }
}

fn queue_has_prefix(pending: &VecDeque<Arc<QueuedInput>>, selected: &[Arc<QueuedInput>]) -> bool {
    selected.len() <= pending.len() && selected.iter().zip(pending).all(|(a, b)| Arc::ptr_eq(a, b))
}

impl AgentQueueHandle {
    /// Create an idle queue that is not attached to an [`AgentSession`].
    ///
    /// Background subagent tasks use this as their in-memory inbox so queued
    /// steering and follow-up input is drained at the child run's turn
    /// boundaries with the same semantics as a session queue.
    pub(crate) fn new_detached() -> Self {
        Self::new(SessionDefaults::default())
    }

    fn new(defaults: SessionDefaults) -> Self {
        let state = PendingQueue {
            steering_mode: defaults.steering_mode,
            follow_up_mode: defaults.follow_up_mode,
            ..PendingQueue::default()
        };
        let (updates, _) = watch::channel(queue_snapshot(&state));
        Self(Arc::new(QueueController {
            state: Mutex::new(state),
            updates,
            prompt_resources: Mutex::default(),
            plugins: Mutex::default(),
            plugin_context: Mutex::default(),
        }))
    }

    fn prompt_resources(&self) -> PromptResources {
        self.0
            .prompt_resources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn expand_prompt(&self, prompt: String) -> Result<String> {
        let resources = self.prompt_resources();
        resources.templates.expand(resources.skills.expand(prompt)?)
    }

    fn set_plugins(&self, plugins: Arc<plugins::PluginManager>) {
        *self
            .0
            .plugins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(plugins);
    }

    fn set_plugin_context(
        &self,
        plugins: Arc<plugins::PluginManager>,
        cwd: PathBuf,
        session_id: String,
        actions: Option<Arc<plugins::PluginActions>>,
    ) {
        *self
            .0
            .plugin_context
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(PluginCommandContext {
            plugins,
            cwd,
            session_id,
            actions,
        });
    }

    fn plugin_context(&self) -> Option<PluginCommandContext> {
        self.0
            .plugin_context
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn plugin_command(&self, text: &str) -> Option<(String, String)> {
        let trimmed = text.trim_start();
        let rest = trimmed.strip_prefix('/')?;
        let mut parts = rest.splitn(2, |character: char| character.is_whitespace());
        let name = parts.next().unwrap_or_default().trim();
        if name.is_empty() {
            return None;
        }
        let args = parts.next().unwrap_or_default().trim().to_owned();
        let plugins = self
            .0
            .plugins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()?;
        plugins
            .commands()
            .any(|command| command.name == name)
            .then(|| (name.to_owned(), args))
    }

    fn queued_text(
        &self,
        text: String,
        images: Vec<ImageContent>,
        expand: bool,
    ) -> Result<QueuedInput> {
        if let Some((name, args)) = self.plugin_command(&text) {
            return Ok(QueuedInput::PluginCommand { name, args });
        }
        let text = if expand {
            self.expand_prompt(text)?
        } else {
            text
        };
        Ok(QueuedInput::Prepared(model::UserInput { text, images }))
    }

    fn queued_raw(&self, text: String, images: Vec<RawImageContent>) -> Result<QueuedInput> {
        if let Some((name, args)) = self.plugin_command(&text) {
            return Ok(QueuedInput::PluginCommand { name, args });
        }
        Ok(QueuedInput::raw(self.expand_prompt(text)?, images))
    }

    /// Describe templates, skills, and plugin commands available to a prompt.
    /// Remote transports use the file name as the resource path.
    pub fn prompt_command_metadata(&self, include_host_paths: bool) -> Value {
        let resources = self.prompt_resources();
        let templates = resources.templates.commands().map(|command| {
            (
                command.name.clone(),
                "prompt",
                &command.description,
                &command.path,
                command.source,
                command.scope,
            )
        });
        let skills = resources.skills.iter().map(|skill| {
            (
                format!("skill:{}", skill.name),
                "skill",
                &skill.description,
                &skill.path,
                skill.source,
                skill.scope,
            )
        });
        let mut commands = templates
            .chain(skills)
            .map(|(name, kind, description, path, source, scope)| {
                let path = if include_host_paths {
                    path.to_string_lossy()
                } else {
                    path.file_name().unwrap_or_default().to_string_lossy()
                };
                serde_json::json!({
                    "name": name,
                    "description": description,
                    "source": kind,
                    "sourceInfo": {
                        "path": path,
                        "source": source,
                        "scope": scope,
                        "origin": "top-level",
                    },
                })
            })
            .collect::<Vec<_>>();
        let plugins = self
            .0
            .plugins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(plugins) = plugins {
            for command in plugins.commands() {
                commands.push(serde_json::json!({
                    "name": command.name,
                    "description": command.description,
                    "source": "plugin",
                    "argumentHint": command.argument_hint,
                    "sourceInfo": {
                        "source": "plugin",
                        "scope": "global",
                        "origin": "top-level",
                    },
                }));
            }
        }
        serde_json::json!({ "commands": commands })
    }

    fn publish(&self, state: &PendingQueue) {
        self.0.updates.send_replace(queue_snapshot(state));
    }

    fn enqueue(&self, behavior: PromptBehavior, input: QueuedInput) -> QueuedInputDisposition {
        let mut state = queue_lock(&self.0.state);
        state.inputs_mut(behavior).push_back(Arc::new(input));
        self.publish(&state);
        QueuedInputDisposition::Queued
    }

    /// Submit a prompt while a run is active. Pi-style prompt submission needs
    /// an explicit behavior while streaming; idle prompts start through
    /// `AgentSession::prompt` instead.
    pub fn prompt(
        &self,
        prompt: impl Into<String>,
        streaming_behavior: Option<PromptBehavior>,
    ) -> Result<PromptDisposition> {
        self.prompt_with_images(prompt, Vec::new(), streaming_behavior)
    }

    /// Submit a text-and-image prompt while a run is active.
    pub fn prompt_with_images(
        &self,
        prompt: impl Into<String>,
        images: Vec<ImageContent>,
        streaming_behavior: Option<PromptBehavior>,
    ) -> Result<PromptDisposition> {
        self.enqueue_prompt(
            self.queued_text(prompt.into(), images, true)?,
            streaming_behavior,
        )
    }

    fn enqueue_prompt(
        &self,
        input: QueuedInput,
        streaming_behavior: Option<PromptBehavior>,
    ) -> Result<PromptDisposition> {
        let mut state = queue_lock(&self.0.state);
        if !state.run.accepts_queued_prompt() {
            anyhow::bail!("agent is not running; start an idle prompt through AgentSession");
        }
        let behavior = streaming_behavior.ok_or_else(|| {
            anyhow::anyhow!("agent is already processing; specify steer or follow-up behavior")
        })?;
        state.inputs_mut(behavior).push_back(Arc::new(input));
        self.publish(&state);
        Ok(PromptDisposition::Queued)
    }

    /// Queue a prompt whose attachments will be normalized when delivered.
    pub async fn prompt_with_raw_images(
        &self,
        prompt: impl Into<String>,
        images: Vec<RawImageContent>,
        streaming_behavior: Option<PromptBehavior>,
    ) -> Result<PromptDisposition> {
        self.enqueue_prompt(self.queued_raw(prompt.into(), images)?, streaming_behavior)
    }

    /// Queue steering input, delivered after the current assistant/tool turn
    /// and before the next model request.
    pub fn steer(&self, message: impl Into<String>) -> QueuedInputDisposition {
        self.steer_with_images(message, Vec::new())
    }

    /// Queue already-prepared steering input with optional images.
    pub fn steer_with_images(
        &self,
        message: impl Into<String>,
        images: Vec<ImageContent>,
    ) -> QueuedInputDisposition {
        match self.queued_text(message.into(), images, false) {
            Ok(input) => self.enqueue(PromptBehavior::Steer, input),
            Err(error) => {
                eprintln!("vanora: could not queue steering input: {error:#}");
                QueuedInputDisposition::Queued
            }
        }
    }

    /// Expand a user command and queue steering with attachments normalized at delivery.
    pub async fn steer_with_raw_images(
        &self,
        message: impl Into<String>,
        images: Vec<RawImageContent>,
    ) -> Result<QueuedInputDisposition> {
        Ok(self.enqueue(
            PromptBehavior::Steer,
            self.queued_raw(message.into(), images)?,
        ))
    }

    /// Queue input to run after the current work and any steering messages.
    pub fn follow_up(&self, message: impl Into<String>) -> QueuedInputDisposition {
        self.follow_up_with_images(message, Vec::new())
    }

    /// Queue already-prepared follow-up input with optional images.
    pub fn follow_up_with_images(
        &self,
        message: impl Into<String>,
        images: Vec<ImageContent>,
    ) -> QueuedInputDisposition {
        match self.queued_text(message.into(), images, false) {
            Ok(input) => self.enqueue(PromptBehavior::FollowUp, input),
            Err(error) => {
                eprintln!("vanora: could not queue follow-up input: {error:#}");
                QueuedInputDisposition::Queued
            }
        }
    }

    /// Expand a user command and queue follow-up with attachments normalized at delivery.
    pub async fn follow_up_with_raw_images(
        &self,
        message: impl Into<String>,
        images: Vec<RawImageContent>,
    ) -> Result<QueuedInputDisposition> {
        Ok(self.enqueue(
            PromptBehavior::FollowUp,
            self.queued_raw(message.into(), images)?,
        ))
    }

    /// Request cancellation of the active provider/tool operation.
    pub fn abort(&self) {
        let cancellation = queue_lock(&self.0.state).cancellation.clone();
        if let Some(cancellation) = cancellation {
            cancellation.cancel();
        }
    }

    /// Remove all pending steering and follow-up input.
    pub fn clear_queue(&self) -> ClearedQueue {
        let mut state = queue_lock(&self.0.state);
        let cleared = ClearedQueue {
            steering: state
                .steering
                .drain(..)
                .map(|input| input.text().to_owned())
                .collect(),
            follow_up: state
                .follow_up
                .drain(..)
                .map(|input| input.text().to_owned())
                .collect(),
        };
        self.publish(&state);
        cleared
    }

    /// Set how many steering inputs are delivered at each poll boundary.
    pub fn set_steering_mode(&self, mode: QueueMode) {
        let mut state = queue_lock(&self.0.state);
        state.steering_mode = mode;
        self.publish(&state);
    }

    /// Set how many follow-up inputs are delivered when the agent would stop.
    pub fn set_follow_up_mode(&self, mode: QueueMode) {
        let mut state = queue_lock(&self.0.state);
        state.follow_up_mode = mode;
        self.publish(&state);
    }

    fn restore_modes(&self, defaults: SessionDefaults) {
        let mut state = queue_lock(&self.0.state);
        state.steering_mode = defaults.steering_mode;
        state.follow_up_mode = defaults.follow_up_mode;
        self.publish(&state);
    }

    /// Read running state, pending counts, and modes under one queue lock.
    pub fn status(&self) -> AgentQueueStatus {
        queue_status(&queue_lock(&self.0.state))
    }

    /// Read current running state, queue contents, and queue modes.
    pub fn snapshot(&self) -> AgentQueueSnapshot {
        queue_snapshot(&queue_lock(&self.0.state))
    }

    /// Subscribe to changes in queue contents, modes, or running state.
    pub fn subscribe(&self) -> watch::Receiver<AgentQueueSnapshot> {
        self.0.updates.subscribe()
    }

    /// Wait until the active run and its final event delivery have settled.
    pub async fn wait_for_idle(&self) {
        let mut updates = self.subscribe();
        while updates.borrow().running {
            if updates.changed().await.is_err() {
                return;
            }
        }
    }

    fn start(&self, run: QueueRunState, cancellation: CancellationToken) -> Result<QueueRunGuard> {
        let mut state = queue_lock(&self.0.state);
        if state.run != QueueRunState::Idle {
            anyhow::bail!("agent is already processing");
        }
        state.run = run;
        state.cancellation = Some(cancellation);
        self.publish(&state);
        Ok(QueueRunGuard(self.clone()))
    }

    fn start_prepared_prompt(&self) {
        let mut state = queue_lock(&self.0.state);
        debug_assert!(matches!(state.run, QueueRunState::PreparingPrompt));
        state.run = QueueRunState::Prompt;
        self.publish(&state);
    }

    fn finish(&self) {
        let mut state = queue_lock(&self.0.state);
        state.run = QueueRunState::Idle;
        state.cancellation = None;
        self.publish(&state);
    }

    pub(crate) async fn take_inputs_for_turn(
        &self,
        allow_follow_up: bool,
        image_resize: Option<&ModelImageResizeOptions>,
        cancellation: &CancellationToken,
    ) -> Result<Vec<model::UserInput>> {
        let mut updates = self.subscribe();
        'select_inputs: loop {
            let (behavior, selected) = {
                let state = queue_lock(&self.0.state);
                let (behavior, mode) = if allow_follow_up && state.steering.is_empty() {
                    (PromptBehavior::FollowUp, state.follow_up_mode)
                } else {
                    (PromptBehavior::Steer, state.steering_mode)
                };
                let inputs = state.inputs(behavior);
                let count = match mode {
                    QueueMode::All => inputs.len(),
                    QueueMode::OneAtATime => 1,
                };
                (
                    behavior,
                    inputs.iter().take(count).cloned().collect::<Vec<_>>(),
                )
            };
            if selected.is_empty() || cancellation.is_cancelled() {
                return Ok(Vec::new());
            }

            let mut command_prompts: Vec<model::UserInput> = Vec::new();
            let mut message_inputs: Vec<Arc<QueuedInput>> = Vec::new();
            for input in &selected {
                match &**input {
                    QueuedInput::PluginCommand { name, args } => {
                        let Some(context) = self.plugin_context() else {
                            eprintln!(
                                "vanora: plugin command /{name} was dropped because no plugin context is active"
                            );
                            continue;
                        };
                        match context
                            .plugins
                            .execute_command_with_actions(
                                name,
                                args,
                                &context.cwd,
                                &context.session_id,
                                context.actions.clone(),
                            )
                            .await
                        {
                            Ok(outcome) => {
                                if let Some(prompt) = outcome.prompt {
                                    command_prompts.push(model::UserInput::text(prompt));
                                }
                            }
                            Err(error) => {
                                eprintln!("vanora: plugin command /{name} failed: {error:#}");
                            }
                        }
                    }
                    _ => message_inputs.push(input.clone()),
                }
            }

            let mut prepared: Vec<model::UserInput> = if message_inputs
                .iter()
                .any(|input| matches!(**input, QueuedInput::Raw { .. }))
            {
                let inputs = message_inputs.clone();
                let image_resize = image_resize.cloned();
                let mut task = tokio::task::spawn_blocking(move || {
                    inputs
                        .iter()
                        .map(|input| input.prepare(image_resize.as_ref()))
                        .collect()
                });
                // The selected inputs stay pending during preparation, so clearing
                // the queue or cancelling a run can leave them out of the transcript.
                loop {
                    tokio::select! {
                        biased;
                        _ = cancellation.cancelled() => {
                            task.abort();
                            return Ok(Vec::new());
                        }
                        result = &mut task => break result.context("queued attachment preparation failed")?,
                        changed = updates.changed() => {
                            changed.context("input queue closed during preparation")?;
                            if !queue_has_prefix(queue_lock(&self.0.state).inputs(behavior), &selected) {
                                task.abort();
                                continue 'select_inputs;
                            }
                        }
                    }
                }
            } else {
                message_inputs
                    .iter()
                    .map(|input| input.prepare(image_resize))
                    .collect()
            };
            prepared.extend(command_prompts);

            let mut state = queue_lock(&self.0.state);
            if cancellation.is_cancelled() {
                return Ok(Vec::new());
            }
            let pending = state.inputs_mut(behavior);
            if !queue_has_prefix(pending, &selected) {
                continue;
            }
            pending.drain(..selected.len());
            self.publish(&state);
            return Ok(prepared);
        }
    }

    fn settle_if_empty(&self) -> bool {
        let mut state = queue_lock(&self.0.state);
        if !state.steering.is_empty() || !state.follow_up.is_empty() {
            return false;
        }
        // Stop accepting prompts for this run while keeping it active until
        // the owner emits the final event and releases the guard.
        state.run = QueueRunState::SettlingPrompt;
        true
    }

    pub(crate) fn has_pending(&self) -> bool {
        let state = queue_lock(&self.0.state);
        !state.steering.is_empty() || !state.follow_up.is_empty()
    }
}

/// Cloneable control for cancelling only an automatic retry delay. This does
/// not cancel the surrounding prompt or an in-flight provider request.
#[derive(Clone, Default)]
pub struct RetryControlHandle(Arc<Mutex<Option<CancellationToken>>>);

impl RetryControlHandle {
    fn begin_retry_delay(&self) -> CancellationToken {
        let token = CancellationToken::new();
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(token.clone());
        token
    }

    fn clear_retry_delay(&self) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// Cancel a pending retry delay. This is a no-op when no retry is pending.
    pub fn abort_retry(&self) {
        let token = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(token) = token {
            token.cancel();
        }
    }
}

#[derive(Default)]
struct BashControlState {
    next_id: u64,
    active: HashMap<u64, CancellationToken>,
    completed: VecDeque<PendingRpcBashResult>,
}

/// Cloneable control for aborting direct RPC bash commands.
#[derive(Clone)]
pub struct BashControlHandle {
    state: Arc<Mutex<BashControlState>>,
    active_count: watch::Sender<usize>,
}

impl BashControlHandle {
    fn begin_bash(&self) -> (u64, CancellationToken) {
        let token = CancellationToken::new();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id = loop {
            state.next_id = state.next_id.wrapping_add(1).max(1);
            if !state.active.contains_key(&state.next_id) {
                break state.next_id;
            }
        };
        state.active.insert(id, token.clone());
        self.active_count.send_replace(state.active.len());
        (id, token)
    }

    fn clear_bash(&self, id: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active.remove(&id);
        self.active_count.send_replace(state.active.len());
    }

    fn queue_completed(
        &self,
        command: String,
        exclude_from_context: bool,
        result: BashExecutionResult,
    ) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .completed
            .push_back(PendingRpcBashResult {
                command,
                exclude_from_context,
                result,
            });
    }

    fn take_completed(&self) -> Vec<PendingRpcBashResult> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .completed
            .drain(..)
            .collect()
    }

    /// Abort every currently running direct bash command.
    pub fn abort_bash(&self) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for token in state.active.values() {
            token.cancel();
        }
    }

    /// Wait until all direct bash commands have stopped.
    pub async fn wait_for_idle(&self) {
        let mut active_count = self.active_count.subscribe();
        loop {
            if *active_count.borrow_and_update() == 0 {
                return;
            }
            if active_count.changed().await.is_err() {
                return;
            }
        }
    }
}

impl Default for BashControlHandle {
    fn default() -> Self {
        let (active_count, _) = watch::channel(0);
        Self {
            state: Arc::new(Mutex::new(BashControlState::default())),
            active_count,
        }
    }
}

struct BashControlGuard(BashControlHandle, u64);

impl Drop for BashControlGuard {
    fn drop(&mut self) {
        self.0.clear_bash(self.1);
    }
}

/// Policy used to decide whether tools that can change external state may run.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    /// Run tools without prompting.
    #[default]
    Allow,
    /// Prompt before each side-effecting tool, unless allowed for this session.
    Ask,
    /// Allow inspection tools and reject tools that can change external state.
    ReadOnly,
}

/// Scheduling policy for tool calls returned by one assistant response.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolExecutionMode {
    /// Prepare calls in assistant order and run eligible tools concurrently.
    #[default]
    Parallel,
    /// Prepare, execute, and finalize each call before starting the next one.
    Sequential,
}

impl fmt::Display for PermissionMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Allow => "allow",
            Self::Ask => "ask",
            Self::ReadOnly => "read-only",
        })
    }
}

impl FromStr for PermissionMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "allow" => Ok(Self::Allow),
            "ask" => Ok(Self::Ask),
            "read-only" | "readonly" | "read_only" => Ok(Self::ReadOnly),
            _ => Err(format!(
                "unknown permission mode {value:?}; expected allow, ask, or read-only"
            )),
        }
    }
}

/// Classify structured state through the built-in native classifier API selected by `model.api`.
pub async fn classify(
    model: &ClassifierModel,
    context: &ClassifierContext,
    options: &ClassifierOptions,
) -> ClassifierResult {
    use classifier::ClassifierApi;

    // Pi's Models.classify validates catalog modality before resolving provider auth or dispatch.
    if let Err(message) = classifier::validate_classifier_input_supported(model, context) {
        return classifier::unsupported_classifier_input_result(
            model,
            message,
            options
                .signal
                .as_ref()
                .is_some_and(classifier::ClassifierSignal::is_aborted),
        );
    }

    match model.api {
        ClassifierApi::TypesafeSystemOne => {
            classifier_typesafe::TypesafeSystemOneClassifier
                .classify(model, context, options)
                .await
        }
        ClassifierApi::CloudflareWorkersAiSystemOne => {
            classifier_cloudflare_system_one::CloudflareWorkersAiSystemOneClassifier
                .classify(model, context, options)
                .await
        }
        ClassifierApi::LlamaCppClassify => {
            classifier_llama_cpp::LlamaCppClassifier
                .classify(model, context, options)
                .await
        }
        ClassifierApi::OpenAiDecisions => {
            classifier_openai_decisions::OpenAiDecisionsClassifier
                .classify(model, context, options)
                .await
        }
    }
}

/// Token counts reported by a provider for one model response.
/// `input_tokens` excludes the separately reported cache counts; `total_tokens`
/// includes input, output, cache-read, and cache-write tokens.
#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
pub struct ProviderUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// Estimated cost calculated from the selected model's catalog rates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<ProviderUsageCost>,
    /// One-hour cache writes, which are included in `cache_write_tokens`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_1h_tokens: Option<u64>,
    /// Reasoning tokens, which are included in `output_tokens`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    pub total_tokens: u64,
}

/// Provider-neutral incremental events for one assistant response stream.
/// These delimit a provider response, not an agent turn; `AgentEvent::TurnEnd`
/// remains the lifecycle event after any tool execution and follow-up calls.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AssistantStreamEvent {
    Start,
    TextStart {
        content_index: usize,
    },
    TextDelta {
        content_index: usize,
        delta: String,
    },
    TextEnd {
        content_index: usize,
        content: String,
    },
    ThinkingStart {
        content_index: usize,
    },
    ThinkingDelta {
        content_index: usize,
        delta: String,
    },
    ThinkingEnd {
        content_index: usize,
        content: String,
    },
    ToolCallStart {
        content_index: usize,
        id: String,
        name: String,
        arguments: String,
    },
    ToolCallDelta {
        content_index: usize,
        delta: String,
    },
    ToolCallEnd {
        content_index: usize,
        id: String,
        name: String,
        arguments: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        arguments_error: Option<String>,
    },
    Done {
        stop_reason: Option<String>,
        usage: Option<ProviderUsage>,
    },
    Error {
        reason: String,
        message: String,
    },
}

/// Per-response cost in USD, with the same buckets used by Pi's usage model.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderUsageCost {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub total: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_from_provider: Option<bool>,
}

/// Runtime inputs used to start a headless agent session.
#[derive(Clone)]
pub struct RunConfig {
    pub provider: ProviderKind,
    /// Selects the provider-native chat protocol where a provider exposes more than one.
    pub api: Option<ProviderApi>,
    pub model: String,
    pub api_key: String,
    /// Explicit API key supplied by the caller, retained in memory so a model
    /// switch within this provider can keep using it. Never persisted.
    pub api_key_override: Option<String>,
    /// Explicit provider base URL supplied by the caller. Never persisted.
    pub base_url_override: Option<String>,
    pub base_url: Option<String>,
    /// Google Cloud project used by Google Vertex when using ADC.
    pub google_cloud_project: Option<String>,
    /// Google Cloud location used by Google Vertex when using ADC.
    pub google_cloud_location: Option<String>,
    pub tool_dir: PathBuf,
    /// Skip automatic AGENTS.md/CLAUDE.md instruction discovery.
    pub no_context_files: bool,
    /// Replace the default system prompt when present.
    pub system_prompt: Option<String>,
    /// Append additional system instructions in order.
    pub append_system_prompt: Vec<String>,
    /// User-wide Markdown subagent definitions (typically `~/.vanora/agents`).
    pub agent_user_dir: PathBuf,
    /// Project Markdown subagent definitions (typically `<tool_dir>/.vanora/agents`).
    pub agent_project_dir: PathBuf,
    /// Provider request options used for each headless model turn.
    pub request_options: ProviderRequestOptions,
    /// Explicit thinking override, kept separate from provider defaults so an
    /// explicit `off` can be persisted and restored without changing the
    /// meaning of an unspecified selection.
    pub thinking_selection: ThinkingSelection,
    /// Policy for tools that may produce side effects.
    pub permission_mode: PermissionMode,
    /// Claude-Code-style preset. When set, it supplies the two-axis policy and
    /// starts plan mode for the `plan` preset. `None` keeps `permission_mode`.
    pub permission_preset: Option<crate::permissions::PermissionPreset>,
    /// Scheduling policy for calls in one assistant response. Parallel is the Pi default.
    pub tool_execution_mode: ToolExecutionMode,
    /// User-configured MCP stdio servers connected for this session.
    pub mcp: McpConfig,
    /// Models available to model cycling. Empty keeps every authenticated
    /// model in the cycle.
    pub scoped_models: Vec<ScopedModel>,
}

/// Run configuration and runtime defaults for starting a new conversation.
#[derive(Clone)]
pub struct SessionStartConfig {
    runtime: RunConfig,
    defaults: SessionDefaults,
}

impl RunConfig {
    /// Configure the queue policies and automatic behaviors of a new session.
    pub fn with_session_defaults(self, defaults: SessionDefaults) -> SessionStartConfig {
        SessionStartConfig {
            runtime: self,
            defaults,
        }
    }
}

impl From<RunConfig> for SessionStartConfig {
    fn from(runtime: RunConfig) -> Self {
        runtime.with_session_defaults(SessionDefaults::default())
    }
}

/// Thinking selection carried across CLI, TUI, and persisted sessions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThinkingSelection {
    /// Use the provider/model configuration's current default.
    Unspecified,
    /// Explicitly disable reasoning.
    Off,
    /// Use a concrete reasoning level.
    Level(ThinkingLevel),
}

/// Direction used when cycling through the ordered authenticated model list.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ModelCycleDirection {
    #[default]
    Forward,
    Backward,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PendingModelSwitch {
    provider_id: String,
    model_id: String,
}

#[derive(Clone, Debug, Default)]
struct PendingSwitchState {
    model: Option<PendingModelSwitch>,
    model_cycle: Option<ModelCycleDirection>,
    thinking: Option<ThinkingSelection>,
    cycle_thinking: bool,
    auto_compaction: Option<bool>,
    auto_retry: Option<bool>,
}

/// Cloneable slot used by RPC frontends to request a model or thinking switch
/// while the session is owned by an in-flight agent run. The agent applies the
/// stored request at the next turn boundary, before its next provider request.
#[derive(Clone, Debug, Default)]
pub struct PendingSwitchHandle {
    state: Arc<Mutex<PendingSwitchState>>,
}

impl PendingSwitchHandle {
    /// Validate that the model exists in the configured catalog and remember it
    /// for the next turn. Credential resolution is deferred until the switch is
    /// applied, so auth failures surface on the next provider request.
    pub fn request_model(&self, provider_id: &str, model_id: &str) -> Result<Value> {
        let model_config = ModelConfig::load_default()?;
        let model = model_config
            .chat_models(provider_id)?
            .into_iter()
            .find(|model| model.id == model_id)
            .or_else(|| model_catalog::find_model(provider_id, model_id))
            .with_context(|| format!("Model not found: {provider_id}/{model_id}"))?;
        let value = model.to_pi_model_value()?;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.model = Some(PendingModelSwitch {
            provider_id: provider_id.to_owned(),
            model_id: model_id.to_owned(),
        });
        state.model_cycle = None;
        Ok(value)
    }

    /// Remember a model-cycle request for the next turn. The configured model
    /// snapshot is resolved when the switch is applied, so the cycled model
    /// reflects the session's current scope and wrapping order.
    pub fn request_model_cycle(&self, direction: ModelCycleDirection) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.model = None;
        state.model_cycle = Some(direction);
    }

    /// Remember a thinking selection for the next turn. Protocol decoding
    /// already restricts level names to the supported set.
    pub fn request_thinking(&self, selection: ThinkingSelection) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.thinking = Some(selection);
        state.cycle_thinking = false;
    }

    /// Remember a thinking-cycle request for the next turn. The next level is
    /// resolved against the model active when the request is applied.
    pub fn request_thinking_cycle(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.thinking = None;
        state.cycle_thinking = true;
    }

    /// Remember an automatic-compaction toggle for the next turn.
    pub fn request_auto_compaction(&self, enabled: bool) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .auto_compaction = Some(enabled);
    }

    /// Remember an automatic-retry toggle for the next turn.
    pub fn request_auto_retry(&self, enabled: bool) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .auto_retry = Some(enabled);
    }

    fn has_pending(&self) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.model.is_some()
            || state.model_cycle.is_some()
            || state.thinking.is_some()
            || state.cycle_thinking
            || state.auto_compaction.is_some()
            || state.auto_retry.is_some()
    }

    fn take(&self) -> PendingSwitchState {
        std::mem::take(
            &mut *self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    fn clear_model(&self) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .model = None;
    }

    fn clear_thinking(&self) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .thinking = None;
    }
}

#[derive(Clone, Debug, Default)]
struct RuntimeProviderOverrides {
    api_key: Option<String>,
    base_url: Option<String>,
    google_cloud_project: Option<String>,
    google_cloud_location: Option<String>,
}

const PI_THINKING_LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

fn supported_thinking_levels(model: &ModelRecord) -> Vec<&'static str> {
    if !model.capabilities.reasoning {
        return vec!["off"];
    }

    PI_THINKING_LEVELS
        .into_iter()
        .filter(|level| {
            let mapped = model
                .thinking_level_map
                .as_ref()
                .and_then(|levels| levels.get(*level));
            if matches!(mapped, Some(None)) {
                return false;
            }
            if matches!(*level, "xhigh" | "max") {
                return matches!(mapped, Some(Some(_)));
            }
            true
        })
        .collect()
}

/// Advance the active model's thinking level in Pi's supported-level order,
/// wrapping after the last level. Returns `None` when the model does not
/// advertise reasoning support.
fn next_thinking_level(
    model: Option<&ModelRecord>,
    current: Option<ThinkingLevel>,
) -> Option<&'static str> {
    let model = model?;
    if !model.capabilities.reasoning {
        return None;
    }
    let levels = supported_thinking_levels(model);
    if levels.is_empty() {
        return None;
    }
    let current = current.map(thinking_level_name).unwrap_or("off");
    let current_index = levels.iter().position(|level| *level == current);
    let next_index = current_index.map_or(0, |index| (index + 1) % levels.len());
    Some(levels[next_index])
}

fn scoped_model_cycle_index(
    scoped_models: &[ScopedModel],
    current_provider: &str,
    current_model: &str,
    direction: ModelCycleDirection,
) -> Option<usize> {
    let current_index = scoped_models
        .iter()
        .position(|scoped| scoped.provider == current_provider && scoped.model_id == current_model);
    model_cycle_index(scoped_models.len(), current_index, direction)
}

fn model_cycle_index(
    model_count: usize,
    current_index: Option<usize>,
    direction: ModelCycleDirection,
) -> Option<usize> {
    match (model_count, current_index) {
        (0, _) => None,
        (1, Some(_)) => None,
        (_, Some(index)) => Some(match direction {
            ModelCycleDirection::Forward => (index + 1) % model_count,
            ModelCycleDirection::Backward => (index + model_count - 1) % model_count,
        }),
        (_, None) => Some(match direction {
            ModelCycleDirection::Forward => 0,
            ModelCycleDirection::Backward => model_count - 1,
        }),
    }
}

/// Resolve the next model in the session's configured cycle order.
///
/// A non-empty scope restricts cycling to its available entries and carries
/// the entry's pinned thinking level. Otherwise the full authenticated model
/// snapshot is used in provider/model order. Both directions wrap, and a
/// current model outside the list enters at the forward or backward end.
fn next_cycle_target(
    providers: &[ConfiguredProviderModels],
    scoped_models: &[ScopedModel],
    current_provider: &str,
    current_model: &str,
    direction: ModelCycleDirection,
) -> Option<(String, String, Option<ThinkingSelection>)> {
    if !scoped_models.is_empty() {
        let available_ids: HashSet<(&str, &str)> = providers
            .iter()
            .flat_map(|provider| {
                provider
                    .models
                    .iter()
                    .map(move |model| (provider.provider.id(), model.id.as_str()))
            })
            .collect();
        let available_scoped: Vec<ScopedModel> = scoped_models
            .iter()
            .filter(|scoped| {
                available_ids.contains(&(scoped.provider.as_str(), scoped.model_id.as_str()))
            })
            .cloned()
            .collect();
        let next_index = scoped_model_cycle_index(
            &available_scoped,
            current_provider,
            current_model,
            direction,
        )?;
        let next = &available_scoped[next_index];
        return Some((
            next.provider.clone(),
            next.model_id.clone(),
            next.thinking_level,
        ));
    }

    let models: Vec<_> = providers
        .iter()
        .flat_map(|provider| {
            provider
                .models
                .iter()
                .map(move |model| (provider.provider.id(), model))
        })
        .collect();
    let current_index = models
        .iter()
        .position(|(provider, model)| *provider == current_provider && model.id == current_model);
    let next_index = model_cycle_index(models.len(), current_index, direction)?;
    let (provider_id, next_model) = models[next_index];
    Some((provider_id.to_owned(), next_model.id.clone(), None))
}

fn clamp_thinking_level<'a>(requested: &str, available: &'a [&'a str]) -> &'a str {
    if let Some(level) = available.iter().find(|level| **level == requested) {
        return level;
    }
    let Some(index) = PI_THINKING_LEVELS
        .iter()
        .position(|candidate| *candidate == requested)
    else {
        return available.first().copied().unwrap_or("off");
    };
    PI_THINKING_LEVELS[index..]
        .iter()
        .copied()
        .find(|candidate| available.contains(candidate))
        .or_else(|| {
            PI_THINKING_LEVELS[..index]
                .iter()
                .rev()
                .copied()
                .find(|candidate| available.contains(candidate))
        })
        .or_else(|| available.first().copied())
        .unwrap_or("off")
}

/// Model identity selected by the active session branch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PersistedModelSelection {
    pub provider: String,
    pub model_id: String,
    pub api: Option<String>,
    pub from_model_change: bool,
}

/// Read the active branch's model selection, falling back to the session's
/// creation metadata for sessions written before model-change entries existed.
pub fn persisted_model_selection(
    snapshot: &vanora_session::SessionSnapshot,
) -> Result<Option<PersistedModelSelection>> {
    if let Some(entry) = snapshot
        .active_branch()?
        .into_iter()
        .rev()
        .find(|entry| entry.kind == "model_change")
    {
        let provider = entry
            .data
            .get("provider")
            .and_then(Value::as_str)
            .with_context(|| format!("model-change entry {} has no provider", entry.id))?;
        let model_id = entry
            .data
            .get("modelId")
            .and_then(Value::as_str)
            .with_context(|| format!("model-change entry {} has no modelId", entry.id))?;
        return Ok(Some(PersistedModelSelection {
            provider: provider.to_owned(),
            model_id: model_id.to_owned(),
            api: entry
                .data
                .get("api")
                .and_then(Value::as_str)
                .map(str::to_owned),
            from_model_change: true,
        }));
    }

    let metadata = &snapshot.metadata.0;
    let (Some(provider), Some(model_id)) = (
        metadata.get("provider").and_then(Value::as_str),
        metadata.get("model").and_then(Value::as_str),
    ) else {
        return Ok(None);
    };
    Ok(Some(PersistedModelSelection {
        provider: provider.to_owned(),
        model_id: model_id.to_owned(),
        api: metadata
            .get("api")
            .and_then(Value::as_str)
            .map(str::to_owned),
        from_model_change: false,
    }))
}

fn model_info_value(
    provider: &str,
    model_id: &str,
    api_override: Option<&str>,
    credential_type: Option<&str>,
) -> Result<Value> {
    let model_config = ModelConfig::load_default()?;
    let model = model_config
        .chat_models(provider)?
        .into_iter()
        .find(|model| model.id == model_id)
        .or_else(|| model_catalog::find_model(provider, model_id));
    let mut value = match model {
        Some(model) => model.to_pi_model_value()?,
        None => serde_json::json!({
            "id": model_id,
            "name": model_id,
            "provider": provider,
        }),
    };
    if let Some(object) = value.as_object_mut() {
        if let Some(api) = api_override {
            object.insert("api".to_owned(), Value::String(api.to_owned()));
        }
        // Pi's model value has no credential field; the session adds the kind
        // of credential it resolved so frontends can mark subscriptions.
        if let Some(credential_type) = credential_type {
            object.insert(
                "credentialType".to_owned(),
                Value::String(credential_type.to_owned()),
            );
        }
    }
    Ok(value)
}

/// Credential kind in use for `provider_id`, when it can be determined.
///
/// An explicit API-key override replaces stored credentials and nothing records
/// its kind, so it stays unknown instead of being guessed. Otherwise the kind
/// the auth resolver reported wins, and the credential store supplies it when
/// the resolver reported none.
fn session_credential_type(
    provider_id: &str,
    has_explicit_api_key: bool,
    resolved: Option<&str>,
) -> Result<Option<String>> {
    if has_explicit_api_key {
        return Ok(None);
    }
    if let Some(resolved) = resolved {
        return Ok(Some(resolved.to_owned()));
    }
    provider::stored_credential_type(provider_id)
}

fn apply_thinking_selection(
    options: &mut ProviderRequestOptions,
    selection: ThinkingSelection,
    configured_reasoning: Option<ThinkingLevel>,
) {
    options.reasoning = match selection {
        ThinkingSelection::Unspecified => configured_reasoning,
        ThinkingSelection::Off => None,
        ThinkingSelection::Level(level) => Some(level),
    };
}

fn thinking_selection_from_name(name: &str) -> ThinkingSelection {
    match name {
        "off" => ThinkingSelection::Off,
        "minimal" => ThinkingSelection::Level(ThinkingLevel::Minimal),
        "low" => ThinkingSelection::Level(ThinkingLevel::Low),
        "medium" => ThinkingSelection::Level(ThinkingLevel::Medium),
        "high" => ThinkingSelection::Level(ThinkingLevel::High),
        "xhigh" => ThinkingSelection::Level(ThinkingLevel::Xhigh),
        "max" => ThinkingSelection::Level(ThinkingLevel::Max),
        _ => unreachable!("Pi thinking level helper returned a known level"),
    }
}

fn normalized_thinking_selection(
    selection: ThinkingSelection,
    model: Option<&ModelRecord>,
) -> ThinkingSelection {
    let ThinkingSelection::Level(level) = selection else {
        return selection;
    };
    let supported = model
        .map(supported_thinking_levels)
        .unwrap_or_else(|| vec!["off"]);
    let level = clamp_thinking_level(thinking_level_name(level), &supported);
    thinking_selection_from_name(level)
}

fn model_record_for_identity(provider_id: &str, model_id: &str) -> Result<Option<ModelRecord>> {
    let model_config = ModelConfig::load_default()?;
    if let Some(model) = model_config
        .chat_models(provider_id)?
        .into_iter()
        .find(|model| model.id == model_id)
    {
        return Ok(Some(model));
    }
    Ok(model_catalog::find_model(provider_id, model_id))
}

fn provider_env_value(options: &ProviderRequestOptions, names: &[&str]) -> Option<String> {
    options
        .env
        .as_ref()
        .and_then(|values| names.iter().find_map(|name| values.get(*name)))
        .filter(|value| !value.is_empty())
        .cloned()
}

fn merge_provider_request_options(
    previous: &ProviderRequestOptions,
    provider_auth: ProviderRequestOptions,
) -> ProviderRequestOptions {
    let mut merged = previous.clone();
    merged.api_key = provider_auth.api_key;
    merged.bearer_token = provider_auth.bearer_token;
    merged.env = provider_auth.env;
    merged.headers = provider_auth.headers;
    merged
}

async fn configured_model_for_selection(
    model_config: &ModelConfig,
    provider_id: &str,
    model_id: &str,
    explicit_api_key: Option<String>,
    base_url: Option<&str>,
) -> Result<(ProviderKind, ModelRecord, ResolvedProviderAuth)> {
    let provider = model_config
        .provider_kind(provider_id)?
        .with_context(|| format!("unknown Vanora provider {provider_id:?}"))?;
    let model = model_config
        .chat_models(provider_id)?
        .into_iter()
        .find(|model| model.id == model_id)
        .with_context(|| format!("Model not found: {provider_id}/{model_id}"))?;
    let api = model.api.parse::<ProviderApi>()?;
    if !provider.chat_apis().contains(&api) {
        anyhow::bail!("provider {} does not use chat API {api}", provider.id());
    }

    let configured = configured_chat_models_with_config(
        Some(provider.clone()),
        None,
        explicit_api_key,
        base_url,
        Some(model_config),
    )
    .await?;
    let available = configured
        .into_iter()
        .next()
        .with_context(|| format!("No API key for {provider_id}/{model_id}"))?;
    let model = available
        .models
        .into_iter()
        .find(|candidate| candidate.id == model_id)
        .with_context(|| format!("Model not found: {provider_id}/{model_id}"))?;
    let auth = apply_configured_model_auth(&available.provider, model_id, available.auth).await?;
    Ok((available.provider, model, auth))
}

struct PreparedModelSwitch {
    provider: ProviderKind,
    api: ProviderApi,
    model: ModelRecord,
    model_id: String,
    model_value: Value,
    provider_client: provider::ProviderClient,
    subagent_config: SubagentConfig,
    request_options: ProviderRequestOptions,
    configured_reasoning: Option<ThinkingLevel>,
    credential_type: Option<String>,
}

async fn prepare_model_switch(
    provider_id: &str,
    model_id: &str,
    request_options: &ProviderRequestOptions,
    thinking_selection: ThinkingSelection,
    runtime_provider_overrides: &HashMap<String, RuntimeProviderOverrides>,
    subagent_config: &SubagentConfig,
) -> Result<PreparedModelSwitch> {
    let runtime_overrides = runtime_provider_overrides.get(provider_id);
    let explicit_api_key = runtime_overrides.and_then(|overrides| overrides.api_key.clone());
    let has_explicit_api_key = explicit_api_key.is_some();
    let base_url_override = runtime_overrides.and_then(|overrides| overrides.base_url.as_deref());
    let model_config = ModelConfig::load_default()?;
    let (provider, model, auth) = configured_model_for_selection(
        &model_config,
        provider_id,
        model_id,
        explicit_api_key,
        base_url_override,
    )
    .await?;
    let credential_type = session_credential_type(
        provider.id(),
        has_explicit_api_key,
        auth.credential_type.as_deref(),
    )?;
    let api = model.api.parse::<ProviderApi>()?;
    if !provider.chat_apis().contains(&api) {
        anyhow::bail!("provider {} does not use chat API {api}", provider.id());
    }
    let base_url = base_url_override
        .map(str::to_owned)
        .or(auth.base_url.clone());
    let configured_reasoning = auth.request_options.reasoning;
    let mut request_options = merge_provider_request_options(request_options, auth.request_options);
    apply_thinking_selection(
        &mut request_options,
        thinking_selection,
        configured_reasoning,
    );
    let project_from_auth = provider_env_value(
        &request_options,
        &["GOOGLE_CLOUD_PROJECT", "GCLOUD_PROJECT"],
    );
    let location_from_auth = provider_env_value(&request_options, &["GOOGLE_CLOUD_LOCATION"]);
    let google_cloud_project = runtime_overrides
        .and_then(|overrides| overrides.google_cloud_project.clone())
        .or(project_from_auth)
        .or_else(|| std::env::var("GOOGLE_CLOUD_PROJECT").ok())
        .or_else(|| std::env::var("GCLOUD_PROJECT").ok());
    let google_cloud_location = runtime_overrides
        .and_then(|overrides| overrides.google_cloud_location.clone())
        .or(location_from_auth)
        .or_else(|| std::env::var("GOOGLE_CLOUD_LOCATION").ok());
    let provider_client = provider::ProviderClient::new(
        provider.clone(),
        Some(api),
        model_id,
        auth.api_key.clone(),
        base_url.clone(),
        google_cloud_project.clone(),
        google_cloud_location.clone(),
    )?;
    let model_value = model.to_pi_model_value()?;

    let mut subagent_config = subagent_config.clone();
    subagent_config.provider = provider.clone();
    subagent_config.api = Some(api);
    subagent_config.model = model_id.to_owned();
    subagent_config.api_key = auth.api_key;
    subagent_config.api_key_override =
        runtime_overrides.and_then(|overrides| overrides.api_key.clone());
    subagent_config.base_url = base_url;
    subagent_config.base_url_override =
        runtime_overrides.and_then(|overrides| overrides.base_url.clone());
    subagent_config.google_cloud_project = google_cloud_project;
    subagent_config.google_cloud_location = google_cloud_location;
    subagent_config.request_options = request_options.clone();
    subagent_config.provider_overrides = runtime_provider_overrides.clone();

    Ok(PreparedModelSwitch {
        provider,
        api,
        model,
        model_id: model_id.to_owned(),
        model_value,
        provider_client,
        subagent_config,
        request_options,
        configured_reasoning,
        credential_type,
    })
}

async fn configured_model_snapshot(
    runtime_provider_overrides: &HashMap<String, RuntimeProviderOverrides>,
) -> Result<Vec<ConfiguredProviderModels>> {
    let model_config = ModelConfig::load_default()?;
    let mut providers =
        configured_chat_models_with_config(None, None, None, None, Some(&model_config)).await?;

    for (provider_id, overrides) in runtime_provider_overrides {
        if overrides.api_key.is_none() && overrides.base_url.is_none() {
            continue;
        }
        let Some(provider) = model_config.provider_kind(provider_id)? else {
            continue;
        };
        let configured = configured_chat_models_with_config(
            Some(provider),
            None,
            overrides.api_key.clone(),
            overrides.base_url.as_deref(),
            Some(&model_config),
        )
        .await?;
        let configured = configured
            .into_iter()
            .find(|configured| configured.provider.id() == provider_id);
        if let Some(configured) = configured {
            if let Some(existing) = providers
                .iter_mut()
                .find(|existing| existing.provider.id() == provider_id)
            {
                *existing = configured;
            } else {
                providers.push(configured);
            }
        } else {
            providers.retain(|existing| existing.provider.id() != provider_id);
        }
    }

    let provider_rank = |provider_id: &str| {
        all_providers()
            .iter()
            .position(|spec| spec.id == provider_id)
            .or_else(|| {
                model_config
                    .provider_ids()
                    .position(|configured_id| configured_id == provider_id)
                    .map(|index| all_providers().len() + index)
            })
            .unwrap_or(usize::MAX)
    };
    providers.sort_by_key(|configured| provider_rank(configured.provider.id()));
    Ok(providers)
}

/// Switch the run's provider to a prepared model and apply the effective
/// thinking selection. A scoped cycle's pinned level overrides the inherited
/// selection; otherwise the current selection is clamped exactly like
/// `set_model`.
#[allow(clippy::too_many_arguments)]
async fn apply_model_switch(
    provider: &mut provider::ProviderClient,
    subagent_config: &mut SubagentConfig,
    request_options: &mut ProviderRequestOptions,
    thinking_selection: &mut ThinkingSelection,
    configured_reasoning: &mut Option<ThinkingLevel>,
    credential_type: &mut Option<String>,
    runtime_provider_overrides: &HashMap<String, RuntimeProviderOverrides>,
    persistence: Option<&Persistence>,
    read_snapshot: &Arc<Mutex<vanora_session::SessionSnapshot>>,
    provider_id: &str,
    model_id: &str,
    thinking_override: Option<ThinkingSelection>,
) -> Result<()> {
    let mut switch = prepare_model_switch(
        provider_id,
        model_id,
        request_options,
        *thinking_selection,
        runtime_provider_overrides,
        subagent_config,
    )
    .await?;
    let effective_selection = match thinking_override {
        Some(selection) => normalized_thinking_selection(selection, Some(&switch.model)),
        None => normalized_thinking_selection(*thinking_selection, Some(&switch.model)),
    };
    apply_thinking_selection(
        &mut switch.request_options,
        effective_selection,
        switch.configured_reasoning,
    );
    switch.subagent_config.request_options.reasoning = switch.request_options.reasoning;
    let identity = provider.history_identity();
    let identity_changed = identity.0 != switch.provider.id()
        || identity.1 != switch.api.as_str()
        || identity.2 != switch.model_id;
    if identity_changed {
        append_session_entry(
            persistence,
            read_snapshot,
            "model_change",
            serde_json::json!({
                "provider": switch.provider.id(),
                "modelId": switch.model_id,
            }),
        )?;
        *provider = switch.provider_client;
        *subagent_config = switch.subagent_config;
        *configured_reasoning = switch.configured_reasoning;
        *request_options = switch.request_options;
        *credential_type = switch.credential_type;
    }
    if effective_selection != *thinking_selection {
        if let Some(data) = thinking_selection_entry(effective_selection) {
            append_session_entry(persistence, read_snapshot, "thinking_level_change", data)?;
        }
        *thinking_selection = effective_selection;
        if !identity_changed {
            apply_thinking_selection(request_options, effective_selection, *configured_reasoning);
            subagent_config.request_options.reasoning = request_options.reasoning;
        }
    }
    Ok(())
}

/// Apply controls queued while a run owned the session. This runs at a turn
/// boundary, before the next provider request is built. Model changes are
/// resolved first, then a thinking cycle advances on the active model, then
/// automatic compaction and retry toggles are persisted on the active branch.
#[allow(clippy::too_many_arguments)]
async fn apply_pending_switches(
    provider: &mut provider::ProviderClient,
    subagent_config: &mut SubagentConfig,
    request_options: &mut ProviderRequestOptions,
    thinking_selection: &mut ThinkingSelection,
    configured_reasoning: &mut Option<ThinkingLevel>,
    credential_type: &mut Option<String>,
    runtime_provider_overrides: &HashMap<String, RuntimeProviderOverrides>,
    persistence: Option<&Persistence>,
    read_snapshot: &Arc<Mutex<vanora_session::SessionSnapshot>>,
    scoped_models: &[ScopedModel],
    auto_compaction_enabled: &mut bool,
    auto_retry_enabled: &mut bool,
    pending: &PendingSwitchHandle,
    sink: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> Result<()> {
    let state = pending.take();
    let previous_model = {
        let (provider_id, api, model_id) = provider.history_identity();
        (provider_id.to_owned(), api.to_owned(), model_id.to_owned())
    };
    let previous_thinking_selection = *thinking_selection;
    let previous_auto_compaction = *auto_compaction_enabled;
    let previous_auto_retry = *auto_retry_enabled;
    if let Some(request) = state.model {
        apply_model_switch(
            provider,
            subagent_config,
            request_options,
            thinking_selection,
            configured_reasoning,
            credential_type,
            runtime_provider_overrides,
            persistence,
            read_snapshot,
            &request.provider_id,
            &request.model_id,
            None,
        )
        .await?;
    } else if let Some(direction) = state.model_cycle {
        let providers = configured_model_snapshot(runtime_provider_overrides).await?;
        let (current_provider, _, current_model) = provider.history_identity();
        if let Some((provider_id, model_id, pinned_thinking_level)) = next_cycle_target(
            &providers,
            scoped_models,
            current_provider,
            current_model,
            direction,
        ) {
            apply_model_switch(
                provider,
                subagent_config,
                request_options,
                thinking_selection,
                configured_reasoning,
                credential_type,
                runtime_provider_overrides,
                persistence,
                read_snapshot,
                &provider_id,
                &model_id,
                pinned_thinking_level,
            )
            .await?;
        }
    }
    if let Some(selection) = state.thinking {
        let (provider_id, _, model_id) = provider.history_identity();
        let model = model_record_for_identity(provider_id, model_id)?;
        let selection = normalized_thinking_selection(selection, model.as_ref());
        if *thinking_selection != selection {
            if let Some(data) = thinking_selection_entry(selection) {
                append_session_entry(persistence, read_snapshot, "thinking_level_change", data)?;
            }
            *thinking_selection = selection;
            apply_thinking_selection(request_options, selection, *configured_reasoning);
            subagent_config.request_options.reasoning = request_options.reasoning;
        }
    } else if state.cycle_thinking {
        let (provider_id, _, model_id) = provider.history_identity();
        let model = model_record_for_identity(provider_id, model_id)?;
        if let Some(next_level) = next_thinking_level(model.as_ref(), request_options.reasoning) {
            let selection = thinking_selection_from_name(next_level);
            if *thinking_selection != selection {
                if let Some(data) = thinking_selection_entry(selection) {
                    append_session_entry(
                        persistence,
                        read_snapshot,
                        "thinking_level_change",
                        data,
                    )?;
                }
                *thinking_selection = selection;
                apply_thinking_selection(request_options, selection, *configured_reasoning);
                subagent_config.request_options.reasoning = request_options.reasoning;
            }
        }
    }
    let next_auto_compaction = state.auto_compaction.unwrap_or(*auto_compaction_enabled);
    let next_auto_retry = state.auto_retry.unwrap_or(*auto_retry_enabled);
    if next_auto_compaction != *auto_compaction_enabled || next_auto_retry != *auto_retry_enabled {
        append_session_entry(
            persistence,
            read_snapshot,
            "agent_settings_change",
            agent_settings_value(AgentSettings {
                auto_compaction_enabled: next_auto_compaction,
                auto_retry_enabled: next_auto_retry,
            }),
        )?;
        *auto_compaction_enabled = next_auto_compaction;
        *auto_retry_enabled = next_auto_retry;
    }

    let current_model = {
        let (provider_id, api, model_id) = provider.history_identity();
        if previous_model.0 == provider_id
            && previous_model.1 == api
            && previous_model.2 == model_id
        {
            None
        } else {
            Some(model_info_value(
                provider_id,
                model_id,
                Some(api),
                credential_type.as_deref(),
            )?)
        }
    };
    if let Some(model) = current_model {
        sink(AgentEvent::SessionModelChanged { model })?;
    }
    if *thinking_selection != previous_thinking_selection
        && let Some(level) = thinking_selection_level_name(*thinking_selection)
    {
        sink(AgentEvent::SessionThinkingLevelChanged {
            level: level.to_owned(),
        })?;
    }
    let auto_compaction_enabled =
        (*auto_compaction_enabled != previous_auto_compaction).then_some(*auto_compaction_enabled);
    let auto_retry_enabled =
        (*auto_retry_enabled != previous_auto_retry).then_some(*auto_retry_enabled);
    if auto_compaction_enabled.is_some() || auto_retry_enabled.is_some() {
        sink(AgentEvent::SessionSettingsChanged {
            auto_compaction_enabled,
            auto_retry_enabled,
        })?;
    }
    Ok(())
}

fn thinking_selection_level_name(selection: ThinkingSelection) -> Option<&'static str> {
    match selection {
        ThinkingSelection::Unspecified => None,
        ThinkingSelection::Off => Some("off"),
        ThinkingSelection::Level(level) => Some(thinking_level_name(level)),
    }
}

fn thinking_selection_entry(selection: ThinkingSelection) -> Option<Value> {
    let thinking_level = match selection {
        ThinkingSelection::Unspecified => return None,
        ThinkingSelection::Off => Value::String("off".to_owned()),
        ThinkingSelection::Level(level) => Value::String(thinking_level_name(level).to_owned()),
    };
    Some(serde_json::json!({ "thinkingLevel": thinking_level }))
}

fn persisted_thinking_selection(
    snapshot: &vanora_session::SessionSnapshot,
) -> Result<ThinkingSelection> {
    let Some(entry) = snapshot
        .active_branch()?
        .into_iter()
        .rev()
        .find(|entry| entry.kind == "thinking_level_change")
    else {
        return Ok(ThinkingSelection::Unspecified);
    };
    let level = entry
        .data
        .get("thinkingLevel")
        .and_then(Value::as_str)
        .with_context(|| format!("thinking-level entry {} has no string level", entry.id))?;
    if level == "off" {
        return Ok(ThinkingSelection::Off);
    }
    let thinking_level = match level {
        "minimal" => ThinkingLevel::Minimal,
        "low" => ThinkingLevel::Low,
        "medium" => ThinkingLevel::Medium,
        "high" => ThinkingLevel::High,
        "xhigh" => ThinkingLevel::Xhigh,
        "max" => ThinkingLevel::Max,
        _ => anyhow::bail!(
            "thinking-level entry {} has invalid level {level:?}",
            entry.id
        ),
    };
    Ok(ThinkingSelection::Level(thinking_level))
}

fn thinking_level_name(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Minimal => "minimal",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::Xhigh => "xhigh",
        ThinkingLevel::Max => "max",
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct AgentSettings {
    auto_compaction_enabled: bool,
    auto_retry_enabled: bool,
}

fn agent_settings_value(settings: AgentSettings) -> Value {
    serde_json::json!({
        "autoCompactionEnabled": settings.auto_compaction_enabled,
        "autoRetryEnabled": settings.auto_retry_enabled,
    })
}

fn decode_agent_settings(data: &Value, entry_id: EntryId) -> Result<AgentSettings> {
    let auto_compaction_enabled = data
        .get("autoCompactionEnabled")
        .and_then(Value::as_bool)
        .with_context(|| {
            format!("agent-settings entry {entry_id} has no boolean autoCompactionEnabled")
        })?;
    let auto_retry_enabled = data
        .get("autoRetryEnabled")
        .and_then(Value::as_bool)
        .with_context(|| {
            format!("agent-settings entry {entry_id} has no boolean autoRetryEnabled")
        })?;
    Ok(AgentSettings {
        auto_compaction_enabled,
        auto_retry_enabled,
    })
}

fn persisted_session_settings(
    snapshot: &vanora_session::SessionSnapshot,
) -> Result<SessionDefaults> {
    let mut settings = snapshot
        .metadata
        .0
        .get("runtimeDefaults")
        .map(SessionDefaults::deserialize)
        .transpose()
        .context("decode session runtime defaults")?
        .unwrap_or_default();
    if let Some(entry) = snapshot
        .active_branch()?
        .into_iter()
        .rev()
        .find(|entry| entry.kind == "agent_settings_change")
    {
        let changes = decode_agent_settings(&entry.data, entry.id)?;
        settings.auto_compaction_enabled = changes.auto_compaction_enabled;
        settings.auto_retry_enabled = changes.auto_retry_enabled;
    }
    Ok(settings)
}

/// Provider and discovery settings inherited by native child agents.
#[derive(Clone)]
pub(crate) struct SubagentConfig {
    pub provider: ProviderKind,
    pub api: Option<ProviderApi>,
    pub model: String,
    pub api_key: String,
    pub api_key_override: Option<String>,
    pub base_url_override: Option<String>,
    pub base_url: Option<String>,
    pub google_cloud_project: Option<String>,
    pub google_cloud_location: Option<String>,
    pub agent_user_dir: PathBuf,
    pub agent_project_dir: PathBuf,
    pub request_options: ProviderRequestOptions,
    pub provider_overrides: HashMap<String, RuntimeProviderOverrides>,
    pub codemode_mode: CodeModeMode,
    pub codemode_inline_budget: Option<usize>,
    pub tool_execution_mode: ToolExecutionMode,
    pub system_prompt: String,
}

impl SubagentConfig {
    fn from_run_config(config: &RunConfig) -> Self {
        Self {
            provider: config.provider.clone(),
            api: config.api,
            model: config.model.clone(),
            api_key: config.api_key.clone(),
            api_key_override: config.api_key_override.clone(),
            base_url_override: config.base_url_override.clone(),
            base_url: config.base_url.clone(),
            google_cloud_project: config.google_cloud_project.clone(),
            google_cloud_location: config.google_cloud_location.clone(),
            agent_user_dir: config.agent_user_dir.clone(),
            agent_project_dir: config.agent_project_dir.clone(),
            request_options: config.request_options.clone(),
            provider_overrides: HashMap::new(),
            codemode_mode: CodeModeMode::On,
            codemode_inline_budget: None,
            tool_execution_mode: config.tool_execution_mode,
            system_prompt: agent::SYSTEM_PROMPT.to_owned(),
        }
    }

    pub(crate) fn provider_overrides_map(
        &self,
    ) -> HashMap<String, (Option<String>, Option<String>)> {
        self.provider_overrides
            .iter()
            .map(|(provider, overrides)| {
                (
                    provider.clone(),
                    (overrides.api_key.clone(), overrides.base_url.clone()),
                )
            })
            .collect()
    }

    pub(crate) fn provider_client(
        &self,
        model_override: Option<&str>,
    ) -> Result<provider::ProviderClient> {
        provider::ProviderClient::new(
            self.provider.clone(),
            self.api,
            model_override.unwrap_or(&self.model),
            self.api_key.clone(),
            self.base_url.clone(),
            self.google_cloud_project.clone(),
            self.google_cloud_location.clone(),
        )
    }
}

/// Prepare a run configuration for resuming a persisted session branch.
/// Model-change entries take precedence over the session header, and only the
/// selected model identity is persisted; provider credentials are resolved
/// again from the active runtime configuration.
pub async fn restore_session_run_config(
    base: &RunConfig,
    snapshot: &vanora_session::SessionSnapshot,
) -> Result<RunConfig> {
    let Some(selection) = persisted_model_selection(snapshot)? else {
        return Ok(base.clone());
    };
    let same_provider = base.provider.id() == selection.provider;
    // The session header records the effective API. A startup model outside
    // the catalog can infer that API from a provider with a single choice.
    if !selection.from_model_change
        && same_provider
        && base.model == selection.model_id
        && selection.api.as_deref().is_none_or(|api| match base.api {
            Some(current) => current.as_str() == api,
            None => matches!(base.provider.chat_apis().as_slice(), [only_api] if only_api.as_str() == api),
        })
    {
        return Ok(base.clone());
    }

    let model_config = ModelConfig::load_default()?;
    let explicit_api_key = same_provider
        .then(|| base.api_key_override.clone())
        .flatten();
    let base_url_override = same_provider
        .then_some(base.base_url_override.as_deref())
        .flatten();
    let (provider, model, auth) = configured_model_for_selection(
        &model_config,
        &selection.provider,
        &selection.model_id,
        explicit_api_key,
        base_url_override,
    )
    .await?;
    let api = selection
        .api
        .as_deref()
        .unwrap_or(&model.api)
        .parse::<ProviderApi>()?;
    if !provider.chat_apis().contains(&api) {
        anyhow::bail!("provider {} does not use chat API {api}", provider.id());
    }
    let project_from_auth = auth
        .request_options
        .env
        .as_ref()
        .and_then(|values| {
            values
                .get("GOOGLE_CLOUD_PROJECT")
                .or_else(|| values.get("GCLOUD_PROJECT"))
        })
        .filter(|value| !value.is_empty())
        .cloned();
    let location_from_auth = auth
        .request_options
        .env
        .as_ref()
        .and_then(|values| values.get("GOOGLE_CLOUD_LOCATION"))
        .filter(|value| !value.is_empty())
        .cloned();

    let mut config = base.clone();
    config.provider = provider;
    config.api = Some(api);
    config.model = model.id;
    config.api_key = auth.api_key;
    config.api_key_override = if same_provider {
        base.api_key_override.clone()
    } else {
        None
    };
    config.base_url_override = if same_provider {
        base.base_url_override.clone()
    } else {
        None
    };
    config.base_url = config.base_url_override.clone().or(auth.base_url);
    config.google_cloud_project = if same_provider {
        base.google_cloud_project.clone().or(project_from_auth)
    } else {
        project_from_auth
    }
    .or_else(|| std::env::var("GOOGLE_CLOUD_PROJECT").ok())
    .or_else(|| std::env::var("GCLOUD_PROJECT").ok());
    config.google_cloud_location = if same_provider {
        base.google_cloud_location.clone().or(location_from_auth)
    } else {
        location_from_auth
    }
    .or_else(|| std::env::var("GOOGLE_CLOUD_LOCATION").ok());
    let configured_reasoning = auth.request_options.reasoning;
    config.request_options =
        merge_provider_request_options(&base.request_options, auth.request_options);
    apply_thinking_selection(
        &mut config.request_options,
        config.thinking_selection,
        configured_reasoning,
    );
    Ok(config)
}

/// Prepare and validate a new fork at `fork_at` without writing the branch
/// first. This lets callers catch model/auth, provider-client, tool-directory,
/// and persisted-entry errors before creating a child session.
pub async fn restore_fork_run_config(
    base: &RunConfig,
    source: &SessionSnapshot,
    fork_at: Option<EntryId>,
) -> Result<RunConfig> {
    let (config, _) = validate_fork_preview(base, source, fork_at).await?;
    Ok(config)
}

/// Prepare a fork and the optional thinking entry to commit with its history.
/// This applies the same explicit thinking override as [`AgentSession::resume`].
pub async fn prepare_session_fork(
    base: &RunConfig,
    source: &SessionSnapshot,
    fork_at: Option<EntryId>,
) -> Result<(RunConfig, Option<(String, Value)>)> {
    let (config, preview) = validate_fork_preview(base, source, fork_at).await?;
    let stored_selection = persisted_thinking_selection(&preview)?;
    let extra_entry = if config.thinking_selection == stored_selection {
        None
    } else {
        thinking_selection_entry(config.thinking_selection)
            .map(|data| ("thinking_level_change".to_owned(), data))
    };
    Ok((config, extra_entry))
}

async fn validate_fork_preview(
    base: &RunConfig,
    source: &SessionSnapshot,
    fork_at: Option<EntryId>,
) -> Result<(RunConfig, SessionSnapshot)> {
    let entries = match fork_at {
        Some(entry_id) => source.branch_to(entry_id)?.into_iter().cloned().collect(),
        None => Vec::new(),
    };
    let preview = SessionSnapshot {
        id: source.id,
        created_at_ms: source.created_at_ms,
        metadata: source.metadata.clone(),
        entries,
        active_leaf: fork_at,
    };
    let mut config = restore_session_run_config(base, &preview).await?;
    apply_session_working_directory(&mut config, &preview, preview.id, false);
    decode_persisted_session(&preview)?;
    let _probe = AgentSession::new(config.clone())?;
    Ok((config, preview))
}

/// Structured lifecycle and output events emitted by the headless agent runtime.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    AgentStart,
    Warning {
        message: String,
    },
    TurnStart {
        turn: usize,
    },
    MessageStart {
        message: Value,
    },
    MessageEnd {
        message: Value,
    },
    TextDelta {
        text: String,
    },
    AssistantStream {
        event: AssistantStreamEvent,
    },
    ToolCallStart {
        id: String,
        name: String,
        input: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        arguments_error: Option<String>,
    },
    /// Read-only edit preview emitted after authorization and before the file write.
    ToolCallPreview {
        id: String,
        details: Value,
    },
    /// A bounded incremental chunk emitted while a Bash or Process tool runs.
    ToolCallOutput {
        id: String,
        delta: String,
        /// True when older bytes were omitted from this update to enforce limits.
        #[serde(default)]
        truncated: bool,
    },
    ToolCallEnd {
        id: String,
        name: String,
        content: String,
        is_error: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
    /// The durable session goal or TODO state changed during tool execution.
    /// Frontends can update state panels before the current agent turn ends.
    GoalTodoStateChanged {
        goal: GoalState,
        todos: TodoState,
    },
    /// The session display name changed.
    SessionInfoChanged {
        name: Option<String>,
    },
    /// A queued model switch was applied at a turn boundary.
    SessionModelChanged {
        model: Value,
    },
    /// A queued thinking selection was applied at a turn boundary.
    SessionThinkingLevelChanged {
        level: String,
    },
    /// Queued automatic settings toggles were applied at a turn boundary.
    SessionSettingsChanged {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        auto_compaction_enabled: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        auto_retry_enabled: Option<bool>,
    },
    CompactionStart {
        reason: CompactionReason,
    },
    CompactionEnd {
        reason: CompactionReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<ManualCompactionResult>,
        aborted: bool,
        will_retry: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_message: Option<String>,
    },
    TurnEnd {
        turn: usize,
        tool_calls: usize,
        usage: Option<ProviderUsage>,
        stop_reason: Option<String>,
        response_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_message: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<Value>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_results: Vec<Value>,
    },
    AutoRetryStart {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        error_message: String,
    },
    AutoRetryEnd {
        success: bool,
        attempt: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        final_error: Option<String>,
    },
    AgentError {
        message: String,
    },
    AgentCancelled,
    AgentEnd,
    /// This prompt invocation has no further automatic continuation.
    AgentSettled {
        aborted: bool,
    },
}

/// Why the agent is compacting its current conversation context.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionReason {
    Manual,
    Threshold,
    Overflow,
}

/// A cloneable signal that asks an in-flight agent prompt to stop.
///
/// Cancellation is cooperative at the agent boundary. The conversation keeps
/// streamed provider output when available and records an aborted assistant
/// turn before returning successfully.
#[derive(Clone, Debug)]
pub struct CancellationToken {
    cancelled: watch::Sender<bool>,
}

impl CancellationToken {
    /// Create a token that has not been cancelled.
    pub fn new() -> Self {
        let (cancelled, _) = watch::channel(false);
        Self { cancelled }
    }

    /// Request cancellation. This operation is synchronous and idempotent.
    pub fn cancel(&self) {
        self.cancelled.send_replace(true);
    }

    /// Check whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        *self.cancelled.borrow()
    }

    pub(crate) async fn cancelled(&self) {
        let mut receiver = self.cancelled.subscribe();
        loop {
            if *receiver.borrow_and_update() {
                return;
            }
            if receiver.changed().await.is_err() {
                return;
            }
        }
    }
}

impl Default for CancellationToken {
    fn default() -> Self {
        Self::new()
    }
}

/// Output returned by a direct headless RPC bash command.
#[derive(Clone, Debug, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BashExecutionResult {
    pub output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub cancelled: bool,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_output_path: Option<String>,
}

struct PendingRpcBashResult {
    command: String,
    exclude_from_context: bool,
    result: BashExecutionResult,
}

/// Cloneable executor for direct JSONL RPC bash commands. It can run shell
/// work while an agent request holds the mutable session, then queues the
/// completed result for the session's next safe transcript boundary.
#[derive(Clone)]
pub struct RpcBashExecutionHandle {
    tool_dir: PathBuf,
    command_executor: Arc<dyn ToolCommandExecutor>,
    control: BashControlHandle,
    denied: Option<String>,
    permissions: SessionPermissions,
}

impl RpcBashExecutionHandle {
    /// Reserve a command synchronously before spawning it so shutdown and
    /// abort can observe it even if its future has not been polled yet.
    pub fn start(
        &self,
        command: impl Into<String>,
        exclude_from_context: bool,
    ) -> RpcBashExecutionTask {
        let (id, cancellation) = self.control.begin_bash();
        RpcBashExecutionTask {
            command: command.into(),
            exclude_from_context,
            tool_dir: self.tool_dir.clone(),
            command_executor: Arc::clone(&self.command_executor),
            control: self.control.clone(),
            denied: self.denied.clone(),
            permissions: self.permissions.clone(),
            cancellation,
            _guard: BashControlGuard(self.control.clone(), id),
        }
    }
}

/// One registered direct RPC bash command.
pub struct RpcBashExecutionTask {
    command: String,
    exclude_from_context: bool,
    tool_dir: PathBuf,
    command_executor: Arc<dyn ToolCommandExecutor>,
    control: BashControlHandle,
    denied: Option<String>,
    permissions: SessionPermissions,
    cancellation: CancellationToken,
    _guard: BashControlGuard,
}

impl RpcBashExecutionTask {
    async fn run<F>(&self, on_output: &mut F) -> Result<BashExecutionResult>
    where
        F: FnMut(&str) -> Result<()> + Send,
    {
        if let Some(reason) = &self.denied {
            bail!("direct bash is not permitted: {reason}");
        }
        let call = crate::model::ToolCall {
            id: "rpc-bash".to_owned(),
            name: "bash".to_owned(),
            input: serde_json::json!({"command": self.command}),
            arguments_error: None,
        };
        let boundary = if self.permissions.sandbox_active {
            Boundary::InsideSandbox
        } else {
            Boundary::SandboxUnavailable
        };
        let decision = decide(
            &PermissionCall::new(&call.name, &call.input),
            &PermissionContext::new(self.permissions.policy, boundary, &self.permissions.rules)
                .with_plan_active(self.permissions.plan.is_active()),
        );
        if decision.action != RuleAction::Allow {
            bail!("direct bash is not permitted: {}", decision.reason);
        }
        tools::run_rpc_bash(
            &self.command,
            &self.tool_dir,
            self.command_executor.as_ref(),
            &self.cancellation,
            on_output,
        )
        .await
    }

    /// Execute a command, stream each observed output delta, and queue its
    /// result to be appended to the conversation at a safe boundary.
    pub async fn execute_and_record<F>(&self, on_output: &mut F) -> Result<BashExecutionResult>
    where
        F: FnMut(&str) -> Result<()> + Send,
    {
        let result = self.run(on_output).await?;
        self.control.queue_completed(
            self.command.clone(),
            self.exclude_from_context,
            result.clone(),
        );
        Ok(result)
    }

    async fn execute<F>(self, on_output: &mut F) -> Result<BashExecutionResult>
    where
        F: FnMut(&str) -> Result<()> + Send,
    {
        self.run(on_output).await
    }
}

/// A headless conversation runtime. Frontends own presentation and send prompts
/// through this object; conversation state remains in the shared core.
pub struct AgentSession {
    provider: provider::ProviderClient,
    /// Credential kind resolved for the session's provider, such as `oauth` or
    /// `api_key`. `None` when nothing records it, such as an explicit API key.
    credential_type: Option<String>,
    tool_dir: PathBuf,
    system_prompt: String,
    /// Whether construction was allowed to discover AGENTS.md/CLAUDE.md.
    context_files_enabled: bool,
    /// Directory whose parent supplies the global user instruction file.
    context_agent_dir: PathBuf,
    /// Explicit system prompt supplied at construction, before context files.
    custom_system_prompt: Option<String>,
    /// Extra system instructions supplied at construction, in order.
    append_system_prompt: Vec<String>,
    tool_workspace: ToolWorkspace,
    command_executor: Arc<dyn ToolCommandExecutor>,
    messages: Vec<model::Message>,
    read_snapshot: Arc<Mutex<vanora_session::SessionSnapshot>>,
    compaction_active: Arc<AtomicBool>,
    retry_excluded_messages: std::collections::HashSet<usize>,
    persistence: Option<Persistence>,
    permission_mode: PermissionMode,
    permission: SessionPermissions,
    tool_execution_mode: ToolExecutionMode,
    interaction: Option<InteractionClient>,
    goal: GoalState,
    todos: TodoState,
    codemode_store: codemode::CodeModeStore,
    session_name: Arc<Mutex<SessionNameState>>,
    session_allowed_tools: std::collections::HashSet<String>,
    subagent_config: SubagentConfig,
    /// Runtime overrides are scoped by provider and never persisted to sessions.
    runtime_provider_overrides: HashMap<String, RuntimeProviderOverrides>,
    background_subagents: BackgroundSubagentManager,
    /// Prompt and tool loadout declared on the previous turn, used to emit
    /// mid-conversation updates when either changes.
    mid_convo_state: agent::MidConvoState,
    request_options: ProviderRequestOptions,
    configured_reasoning: Option<ThinkingLevel>,
    thinking_selection: ThinkingSelection,
    scoped_models: Vec<ScopedModel>,
    auto_compaction_enabled: bool,
    auto_retry_enabled: bool,
    retry_policy: agent::RetryPolicy,
    compaction_settings: agent::CompactionSettings,
    retry_control: RetryControlHandle,
    bash_control: BashControlHandle,
    queue: AgentQueueHandle,
    pending_switch: PendingSwitchHandle,
    mcp: mcp::McpClientManager,
    plugins: Arc<plugins::PluginManager>,
    plugins_started: bool,
    settings: Option<Arc<VanoraSettings>>,
}

/// Result returned after a frontend (not model) goal mutation.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GoalActionResult {
    /// User-facing message produced by the goal state machine.
    pub message: String,
    /// Complete goal state after the mutation.
    pub goal: GoalState,
}

/// Result returned after a manual headless context compaction.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManualCompactionResult {
    /// Text summary for local compaction. Provider-native opaque checkpoints
    /// do not expose a textual summary and return `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Estimated context size immediately before compaction.
    pub tokens_before: u64,
    /// Estimated projected context size after the checkpoint is stored.
    pub estimated_tokens_after: u64,
    /// First retained session entry, when the compaction keeps a message tail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_kept_entry_id: Option<String>,
    /// Number of prior conversation messages retained outside the summary.
    pub retained_messages: usize,
    /// Usage reported by the summary or provider-native compaction call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ProviderUsage>,
}

struct Persistence {
    store: SessionStore,
    id: SessionId,
}

fn session_metadata(
    provider: &provider::ProviderClient,
    defaults: SessionDefaults,
    parent_session: Option<&str>,
    working_directory: &Path,
) -> SessionMetadata {
    let (provider, api, model) = provider.history_identity();
    let mut metadata = serde_json::json!({
        "provider": provider,
        "api": api,
        "model": model,
        "runtimeDefaults": defaults,
        "cwd": working_directory.to_string_lossy(),
    });
    if let Some(parent_session) = parent_session {
        metadata["parentSession"] = Value::String(parent_session.to_owned());
    }
    SessionMetadata::new(metadata)
}

/// Return the working directory stored in a session header, if present.
pub fn session_working_directory(snapshot: &SessionSnapshot) -> Option<PathBuf> {
    snapshot.cwd().map(Path::to_path_buf)
}

/// Apply the session's recorded working directory to a resumed run config.
/// Missing metadata keeps the caller's directory and emits a warning.
fn apply_session_working_directory(
    config: &mut RunConfig,
    snapshot: &SessionSnapshot,
    session_id: SessionId,
    explicit_override: bool,
) {
    if explicit_override {
        return;
    }
    match session_working_directory(snapshot) {
        Some(cwd) => {
            config.agent_project_dir = cwd.join(".vanora/agents");
            config.tool_dir = cwd;
        }
        None => eprintln!(
            "vanora: warning: session {session_id} has no stored working directory; using {}",
            config.tool_dir.display()
        ),
    }
}

fn empty_session_snapshot(metadata: SessionMetadata) -> vanora_session::SessionSnapshot {
    vanora_session::SessionSnapshot {
        id: SessionId::new(),
        created_at_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64,
        metadata,
        entries: Vec::new(),
        active_leaf: None,
    }
}

/// Append a conversation message to the active branch. Compaction checkpoint
/// envelopes become Pi-shaped `compaction` entries; everything else stays a
/// `message` entry.
fn append_conversation_message(
    persistence: Option<&Persistence>,
    read_snapshot: &Arc<Mutex<vanora_session::SessionSnapshot>>,
    message: &model::Message,
    message_entry_ids: &[EntryId],
) -> Result<vanora_session::SessionEntry> {
    if let Some(data) = agent::compaction_entry_data(message, message_entry_ids) {
        return append_session_entry(persistence, read_snapshot, COMPACTION_ENTRY_KIND, data);
    }
    append_session_entry(
        persistence,
        read_snapshot,
        "message",
        serde_json::to_value(message)?,
    )
}

fn append_session_entry(
    persistence: Option<&Persistence>,
    read_snapshot: &Arc<Mutex<vanora_session::SessionSnapshot>>,
    kind: impl Into<String>,
    data: Value,
) -> Result<vanora_session::SessionEntry> {
    if let Some(persistence) = persistence {
        return Ok(persistence.store.append(persistence.id, kind, data)?);
    }

    let mut snapshot = read_snapshot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = vanora_session::SessionEntry {
        id: EntryId::new(),
        parent_id: snapshot.active_leaf,
        created_at_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64,
        kind: kind.into(),
        data,
    };
    snapshot.active_leaf = Some(entry.id);
    snapshot.entries.push(entry.clone());
    Ok(entry)
}

/// Entry IDs that decode to one runtime message, in conversation order.
/// Checkpoints and non-empty branch summaries are part of the transcript that
/// compaction indices address, so they keep the message-index mapping aligned.
fn is_projected_message_entry(entry: &SessionEntry) -> bool {
    match entry.kind.as_str() {
        "message" | COMPACTION_ENTRY_KIND => true,
        BRANCH_SUMMARY_ENTRY_KIND => BranchSummaryData::from_entry(entry)
            .is_some_and(|summary| !summary.summary.trim().is_empty()),
        _ => false,
    }
}

fn active_message_entry_ids(
    persistence: Option<&Persistence>,
    read_snapshot: &Arc<Mutex<vanora_session::SessionSnapshot>>,
) -> Result<Vec<EntryId>> {
    let entry_ids = if let Some(persistence) = persistence {
        let snapshot = persistence.store.load(persistence.id)?;
        snapshot
            .active_branch()?
            .into_iter()
            .filter(|entry| is_projected_message_entry(entry))
            .map(|entry| entry.id)
            .collect()
    } else {
        let snapshot = read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        snapshot
            .active_branch()?
            .into_iter()
            .filter(|entry| is_projected_message_entry(entry))
            .map(|entry| entry.id)
            .collect()
    };
    Ok(entry_ids)
}

fn persist_rpc_bash_result<F>(
    completed: PendingRpcBashResult,
    messages: &mut Vec<model::Message>,
    retry_excluded_messages: &mut std::collections::HashSet<usize>,
    persistence: Option<&Persistence>,
    read_snapshot: &Arc<Mutex<vanora_session::SessionSnapshot>>,
    sink: &mut F,
) -> Result<()>
where
    F: FnMut(AgentEvent) -> Result<()>,
{
    let context_output = if completed.result.output.is_empty() {
        "(no output)"
    } else {
        &completed.result.output
    };
    let context_output = if let Some(path) = completed.result.full_output_path.as_deref() {
        format!("{context_output}\n\n[Full output: {path}]")
    } else {
        context_output.to_owned()
    };
    let message = model::Message::User(format!(
        "Ran `{}`\n```\n{context_output}\n```",
        completed.command
    ));
    let message_index = messages.len();
    let mut entry_data = serde_json::to_value(&message)?;
    if let Some(object) = entry_data.as_object_mut() {
        object.insert(model::RPC_BASH_ENTRY_FIELD.to_owned(), Value::Bool(true));
    }
    let message_entry = append_session_entry(persistence, read_snapshot, "message", entry_data)?;
    messages.push(message.clone());
    if completed.exclude_from_context {
        append_session_entry(
            persistence,
            read_snapshot,
            "context_edit",
            serde_json::json!({
                "excludeEntryIds": [message_entry.id.to_string()],
                "reason": "rpc_bash_excluded",
            }),
        )?;
        retry_excluded_messages.insert(message_index);
    }
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64;
    sink(AgentEvent::MessageEnd {
        message: message.pi_event_value(timestamp)?,
    })?;
    Ok(())
}

fn persist_completed_rpc_bash_results<F>(
    control: &BashControlHandle,
    messages: &mut Vec<model::Message>,
    retry_excluded_messages: &mut std::collections::HashSet<usize>,
    persistence: Option<&Persistence>,
    read_snapshot: &Arc<Mutex<vanora_session::SessionSnapshot>>,
    sink: &mut F,
) -> Result<usize>
where
    F: FnMut(AgentEvent) -> Result<()>,
{
    let completed = control.take_completed();
    let count = completed.len();
    for result in completed {
        persist_rpc_bash_result(
            result,
            messages,
            retry_excluded_messages,
            persistence,
            read_snapshot,
            sink,
        )?;
    }
    Ok(count)
}

fn terminal_failure_assistant_message(
    provider: &provider::ProviderClient,
    error_message: &str,
    aborted: bool,
    partial_text: &str,
) -> Result<(model::Message, Value)> {
    let (provider_id, api, model_id) = provider.history_identity();
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64;
    let stop_reason = if aborted { "aborted" } else { "error" };
    let usage = ProviderUsage::default();
    let completion = model::Completion {
        text: partial_text.to_owned(),
        usage: Some(usage.clone()),
        stop_reason: Some(stop_reason.to_owned()),
        error_message: Some(error_message.to_owned()),
        content: vec![model::PiAssistantContent::Text(model::PiTextContent {
            text: partial_text.to_owned(),
            text_signature: None,
        })],
        ..model::Completion::default()
    };
    let replay =
        completion.to_pi_assistant_message(provider_id, api, model_id, None, "", timestamp, None);
    let message = model::Message::Assistant {
        text: partial_text.to_owned(),
        tool_calls: Vec::new(),
        usage: Some(usage),
        stop_reason: Some(stop_reason.to_owned()),
        response_id: None,
        replay: Some(replay),
    };
    let event = message.pi_event_value(timestamp)?;
    Ok((message, event))
}

struct QueueRunGuard(AgentQueueHandle);

impl Drop for QueueRunGuard {
    fn drop(&mut self) {
        self.0.finish();
    }
}

type DecodedPersistedSession = (
    Vec<model::Message>,
    std::collections::HashSet<usize>,
    GoalState,
    TodoState,
    PlanState,
    codemode::CodeModeStore,
    SessionDefaults,
);

fn decode_persisted_session(
    snapshot: &vanora_session::SessionSnapshot,
) -> Result<DecodedPersistedSession> {
    let mut messages = Vec::new();
    let mut message_entry_ids = Vec::new();
    let mut excluded_entry_ids = std::collections::HashSet::new();
    let mut goal = GoalState::default();
    let mut todos = TodoState::default();
    let mut plan = PlanState::default();
    let mut codemode_store = codemode::CodeModeStore::default();
    for entry in snapshot.active_branch()? {
        match entry.kind.as_str() {
            "message" => {
                messages.push(serde_json::from_value(entry.data.clone()).with_context(|| {
                    format!("decode persisted conversation entry {}", entry.id)
                })?);
                message_entry_ids.push(entry.id);
            }
            COMPACTION_ENTRY_KIND => {
                messages.push(
                    agent::compaction_entry_message(&entry.data).with_context(|| {
                        format!("decode persisted compaction entry {}", entry.id)
                    })?,
                );
                message_entry_ids.push(entry.id);
            }
            "context_edit" => {
                if let Some(entry_ids) = entry.data.get("excludeEntryIds").and_then(Value::as_array)
                {
                    for value in entry_ids {
                        let value = value.as_str().with_context(|| {
                            format!("context edit entry {} has a non-string target ID", entry.id)
                        })?;
                        excluded_entry_ids.insert(value.parse::<EntryId>().with_context(|| {
                            format!("context edit entry {} has an invalid target ID", entry.id)
                        })?);
                    }
                }
            }
            "goal_state" => {
                goal = serde_json::from_value(entry.data.clone())
                    .with_context(|| format!("decode persisted goal state entry {}", entry.id))?;
            }
            "todo_state" => {
                todos = serde_json::from_value(entry.data.clone())
                    .with_context(|| format!("decode persisted TODO state entry {}", entry.id))?;
            }
            "plan_state" => {
                plan = serde_json::from_value(entry.data.clone())
                    .with_context(|| format!("decode persisted plan state entry {}", entry.id))?;
            }
            "codemode_store" => {
                let writes: codemode::StoreWrites = serde_json::from_value(entry.data.clone())
                    .with_context(|| {
                        format!("decode persisted CodeMode store entry {}", entry.id)
                    })?;
                codemode::apply_store_writes(&mut codemode_store, &writes);
            }
            "branch_summary" => {
                let summary = BranchSummaryData::from_entry(entry).with_context(|| {
                    format!("decode persisted branch summary entry {}", entry.id)
                })?;
                if !summary.summary.trim().is_empty() {
                    messages.push(model::Message::UserAt {
                        text: agent::branch_summary::branch_summary_context_text(&summary.summary),
                        timestamp: entry.created_at_ms,
                    });
                }
            }
            "thinking_level_change" | "model_change" | "agent_settings_change" | "label" => {}
            // Pi ignores entry types it does not understand so a newer writer
            // can add bookkeeping records without making the session
            // unresumable. Structural validation happens in the session store.
            _ => {}
        }
    }
    let retry_excluded_messages = message_entry_ids
        .iter()
        .enumerate()
        .filter_map(|(index, entry_id)| excluded_entry_ids.contains(entry_id).then_some(index))
        .collect();
    Ok((
        messages,
        retry_excluded_messages,
        goal,
        todos,
        plan,
        codemode_store,
        persisted_session_settings(snapshot)?,
    ))
}

/// A cloneable reader for a session's latest saved or in-memory state.
///
/// It can be used while another task mutably owns the corresponding
/// [`AgentSession`], which lets RPC frontends answer read-only history queries
/// during a model run without borrowing the agent or blocking its command loop.
#[derive(Clone)]
pub struct SessionReadHandle {
    source: SessionReadSource,
    working_directory: PathBuf,
    compaction_active: Arc<AtomicBool>,
}

pub(crate) struct CompactionActivityGuard<'a> {
    active: &'a AtomicBool,
    previous: bool,
}

impl<'a> CompactionActivityGuard<'a> {
    pub(crate) fn enter(active: &'a AtomicBool) -> Self {
        let previous = active.swap(true, Ordering::AcqRel);
        Self { active, previous }
    }
}

impl Drop for CompactionActivityGuard<'_> {
    fn drop(&mut self) {
        self.active.store(self.previous, Ordering::Release);
    }
}

#[derive(Clone)]
enum SessionReadSource {
    Persistent { store: SessionStore, id: SessionId },
    Memory(Arc<Mutex<vanora_session::SessionSnapshot>>),
}

/// Cloneable control for reading and changing one session's display name.
#[derive(Clone)]
pub struct SessionNameHandle {
    state: Arc<Mutex<SessionNameState>>,
    read_snapshot: Arc<Mutex<vanora_session::SessionSnapshot>>,
}

#[derive(Default)]
struct SessionNameState {
    name: Option<String>,
    persistence: Option<(SessionStore, SessionId)>,
}

impl SessionNameHandle {
    /// Return the current display name, if one is set.
    pub fn get(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .name
            .clone()
    }

    /// Set the display name. Empty or whitespace-only names are rejected,
    /// matching Pi's RPC behavior.
    pub fn set(&self, name: &str) -> Result<()> {
        let name = name.trim();
        if name.is_empty() {
            anyhow::bail!("Session name cannot be empty");
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((store, id)) = &state.persistence {
            store.set_display_name(*id, name.to_owned())?;
        }
        let mut snapshot = self
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(metadata) = snapshot.metadata.0.as_object_mut() {
            metadata.insert("name".to_owned(), Value::String(name.to_owned()));
        }
        state.name = Some(name.to_owned());
        Ok(())
    }
}

/// A consistent view of the active conversation and its recorded entries.
#[derive(Clone, Debug)]
pub struct SessionReadSnapshot {
    pub session_id: Option<SessionId>,
    pub session_name: Option<String>,
    pub message_count: usize,
    pub stats: SessionStatsSnapshot,
    /// Pi-shaped model information selected on the active branch.
    pub model: Option<Value>,
    /// Explicit thinking choice on the active branch, if one was persisted.
    pub thinking_selection: ThinkingSelection,
    /// Whether automatic context compaction is enabled on the active branch.
    pub auto_compaction_enabled: bool,
    /// Whether automatic transient-error retries are enabled on the active branch.
    pub auto_retry_enabled: bool,
    pub goal: Value,
    pub todos: Value,
    pub plan: Value,
    pub messages: Vec<Value>,
    pub fork_messages: Vec<Value>,
    pub entries: Vec<Value>,
    /// Current labels by target entry ID, matching Pi's `labelsById` map.
    pub labels: HashMap<String, SessionEntryLabel>,
    /// Nested projection of the entries. Empty when loaded with
    /// [`SessionReadHandle::load_flat`].
    pub tree: Vec<Value>,
    pub active_leaf: Option<String>,
    pub last_assistant_text: Option<String>,
}

/// Ordering of siblings in the nested history projection. Roots retain append order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionTreeOrder {
    Append,
    Timestamp,
}

/// Statistics that can be verified from message entries across the
/// session tree. Local and Codex compaction usage is counted from persisted
/// checkpoint records when the provider reports it. `session_file` is `None`
/// because Vanora stores sessions in its own managed store. `context_usage` is
/// filled by [`AgentSession::session_stats`]; a snapshot read without the live
/// agent leaves it `None`.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStatsSnapshot {
    pub session_file: Option<String>,
    pub session_id: Option<String>,
    pub user_messages: usize,
    pub assistant_messages: usize,
    pub tool_calls: usize,
    pub tool_results: usize,
    pub total_messages: usize,
    pub tokens: SessionStatsTokens,
    pub cost: f64,
    pub context_usage: Option<Value>,
}

/// Token totals included in [`SessionStatsSnapshot`].
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStatsTokens {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub total: u64,
}

fn compute_session_stats(
    snapshot: &vanora_session::SessionSnapshot,
    session_id: Option<SessionId>,
) -> SessionStatsSnapshot {
    let mut stats = SessionStatsSnapshot {
        session_id: session_id.map(|id| id.to_string()),
        ..SessionStatsSnapshot::default()
    };
    for entry in &snapshot.entries {
        if entry.kind == BRANCH_SUMMARY_ENTRY_KIND {
            if let Some(summary) = BranchSummaryData::from_entry(entry)
                && let Some(usage) = summary.usage.as_ref()
            {
                add_session_usage(&mut stats, usage);
            }
            continue;
        }
        if entry.kind == COMPACTION_ENTRY_KIND {
            // The summary request was billed, but a compaction record is not a
            // conversation message. Read usage only from the Pi-shaped field so
            // the copy embedded in `details` cannot be counted twice.
            if let Some(usage) = entry.data.get("usage").filter(|usage| usage.is_object()) {
                add_session_usage(&mut stats, usage);
            }
            continue;
        }
        if entry.kind != "message" {
            continue;
        }
        let payload = entry.data.get("payload");
        let message_type = entry.data.get("type").and_then(Value::as_str);
        if let Some(user) = model::user_entry_content(&entry.data) {
            stats.total_messages = stats.total_messages.saturating_add(1);
            // Pi records RPC bash output as a bashExecution message rather than
            // user input, so it contributes to the total but not user_messages.
            if !user.rpc_bash {
                stats.user_messages = stats.user_messages.saturating_add(1);
            }
            continue;
        }
        if message_type == Some("assistant") && is_compaction_checkpoint_payload(payload) {
            // Checkpoint envelopes are internal storage records, not assistant
            // responses, but their summary request usage was still billed.
            if let Some(payload) = payload {
                let usage = payload
                    .get("usage")
                    .filter(|usage| usage.is_object())
                    .cloned()
                    .or_else(|| compaction_checkpoint_usage(Some(payload)));
                if let Some(usage) = usage {
                    add_session_usage(&mut stats, &usage);
                }
            }
            continue;
        }
        stats.total_messages = stats.total_messages.saturating_add(1);
        match message_type {
            Some("assistant") => {
                stats.assistant_messages = stats.assistant_messages.saturating_add(1);
                let tool_call_count = payload
                    .and_then(|payload| payload.get("replay"))
                    .and_then(|replay| replay.get("content"))
                    .and_then(Value::as_array)
                    .map(|content| {
                        content
                            .iter()
                            .filter(|block| {
                                block.get("type").and_then(Value::as_str) == Some("toolCall")
                            })
                            .count()
                    })
                    .or_else(|| {
                        payload
                            .and_then(|payload| payload.get("tool_calls"))
                            .and_then(Value::as_array)
                            .map(Vec::len)
                    })
                    .unwrap_or_default();
                stats.tool_calls = stats.tool_calls.saturating_add(tool_call_count);
                let usage = payload
                    .and_then(|payload| payload.get("usage"))
                    .filter(|usage| usage.is_object())
                    .or_else(|| {
                        payload
                            .and_then(|payload| payload.get("replay"))
                            .and_then(|replay| replay.get("usage"))
                    });
                if let Some(usage) = usage {
                    add_session_usage(&mut stats, usage);
                }
            }
            Some("tool_result") => {
                stats.tool_results = stats.tool_results.saturating_add(1);
                if let Some(usage) = payload
                    .and_then(|payload| payload.get("replay"))
                    .and_then(|replay| replay.get("usage"))
                {
                    add_session_usage(&mut stats, usage);
                }
            }
            _ => {}
        }
    }
    stats.tokens.total = stats
        .tokens
        .input
        .saturating_add(stats.tokens.output)
        .saturating_add(stats.tokens.cache_read)
        .saturating_add(stats.tokens.cache_write);
    stats
}

fn is_compaction_checkpoint_payload(payload: Option<&Value>) -> bool {
    payload
        .and_then(|payload| payload.get("stop_reason"))
        .and_then(Value::as_str)
        .is_some_and(|stop_reason| {
            stop_reason == crate::model::COMPACTION_CHECKPOINT_STOP_REASON
                || stop_reason == crate::model::CODEX_SERVER_COMPACTION_STOP_REASON
        })
}

fn compaction_checkpoint_usage(payload: Option<&Value>) -> Option<Value> {
    let payload = payload?;
    let stop_reason = payload.get("stop_reason").and_then(Value::as_str)?;
    if stop_reason != crate::model::COMPACTION_CHECKPOINT_STOP_REASON
        && stop_reason != crate::model::CODEX_SERVER_COMPACTION_STOP_REASON
    {
        return None;
    }

    let response_id = payload.get("response_id").and_then(Value::as_str)?;
    serde_json::from_str::<Value>(response_id)
        .ok()?
        .get("usage")
        .filter(|usage| usage.is_object())
        .cloned()
}

fn add_session_usage(stats: &mut SessionStatsSnapshot, usage: &Value) {
    let bucket = |snake_case: &str, camel_case: &str| {
        usage
            .get(snake_case)
            .or_else(|| usage.get(camel_case))
            .and_then(Value::as_u64)
            .unwrap_or_default()
    };
    stats.tokens.input = stats
        .tokens
        .input
        .saturating_add(bucket("input_tokens", "input"));
    stats.tokens.output = stats
        .tokens
        .output
        .saturating_add(bucket("output_tokens", "output"));
    stats.tokens.cache_read = stats
        .tokens
        .cache_read
        .saturating_add(bucket("cache_read_tokens", "cacheRead"));
    stats.tokens.cache_write = stats
        .tokens
        .cache_write
        .saturating_add(bucket("cache_write_tokens", "cacheWrite"));
    if let Some(cost) = usage
        .get("cost")
        .and_then(|cost| cost.get("total"))
        .and_then(Value::as_f64)
    {
        stats.cost += cost;
    }
}

impl SessionReadSnapshot {
    /// Project flat entries into a nested tree for callers that need it.
    /// The depth budget includes the outer tree array and all encoded values.
    pub fn nested_tree(
        &self,
        order: SessionTreeOrder,
        max_json_depth: usize,
        encode_entry: impl FnMut(&Value) -> Value,
    ) -> Result<Vec<Value>> {
        let mut tree = build_session_tree(&self.entries, order, max_json_depth, encode_entry)?;
        attach_session_tree_labels(&mut tree, &self.labels);
        Ok(tree)
    }

    /// Return every session entry after `since`, in append order. The cursor
    /// must identify an entry in this session; omitting it returns all entries.
    pub fn entries_since(&self, since: Option<&str>) -> Result<Vec<Value>> {
        let start = match since {
            Some(raw_id) => {
                let id = raw_id
                    .parse::<vanora_session::EntryId>()
                    .with_context(|| format!("invalid session entry cursor {raw_id:?}"))?;
                let id = id.to_string();
                let position = self
                    .entries
                    .iter()
                    .position(|entry| entry.get("id").and_then(Value::as_str) == Some(id.as_str()))
                    .ok_or_else(|| {
                        anyhow::anyhow!("session entry cursor {raw_id:?} was not found")
                    })?;
                position + 1
            }
            None => 0,
        };
        Ok(self.entries.iter().skip(start).cloned().collect())
    }
}

impl SessionReadHandle {
    /// Whether the agent is currently running manual or automatic compaction.
    pub fn is_compacting(&self) -> bool {
        self.compaction_active.load(Ordering::Acquire)
    }

    fn load_session_snapshot(&self) -> Result<vanora_session::SessionSnapshot> {
        match &self.source {
            SessionReadSource::Persistent { store, id } => Ok(store.load(*id)?),
            SessionReadSource::Memory(snapshot) => Ok(snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()),
        }
    }

    /// Absolute JSONL path for a persistent session, or `None` for an
    /// in-memory session that has no file identity.
    pub fn session_file(&self) -> Option<PathBuf> {
        match &self.source {
            SessionReadSource::Persistent { store, id } => {
                let sessions_dir = store
                    .sessions_dir()
                    .canonicalize()
                    .unwrap_or_else(|_| store.sessions_dir().to_path_buf());
                Some(sessions_dir.join(format!("{id}.jsonl")))
            }
            SessionReadSource::Memory(_) => None,
        }
    }

    /// Write the complete session tree as a standalone HTML file.
    /// A relative output path is resolved from the session working directory.
    pub fn export_html(&self, output_path: Option<&str>) -> Result<PathBuf> {
        let snapshot = self.load_session_snapshot()?;
        export_html::export_session_html(
            &snapshot,
            &self.working_directory,
            output_path.map(Path::new),
        )
    }

    /// Load a consistent snapshot, including the nested entry tree.
    pub fn load(&self) -> Result<SessionReadSnapshot> {
        let mut snapshot = self.load_flat()?;
        snapshot.tree = snapshot.nested_tree(SessionTreeOrder::Append, usize::MAX, Value::clone)?;
        Ok(snapshot)
    }

    /// Load a consistent snapshot with entries in append order and their parent IDs.
    /// The `tree` field is empty. Use [`Self::load`] for the nested projection.
    pub fn load_flat(&self) -> Result<SessionReadSnapshot> {
        self.load_projected(None).map(|(snapshot, _)| snapshot)
    }

    /// Load the latest entries of the selected branch in ancestor-to-leaf order.
    ///
    /// The snapshot's entries, messages, fork messages and last assistant text
    /// cover just the page. Session state and the message count describe the
    /// full active branch, and statistics describe the whole session tree.
    /// When older ancestors exist, the second return value identifies the
    /// first entry as an exclusive anchor for [`session_history_page`].
    /// The byte target measures compact JSON entries and admits one whole
    /// entry even when it exceeds that target.
    pub fn load_recent_active(
        &self,
        max_entries: NonZeroUsize,
        max_entry_bytes: usize,
    ) -> Result<(SessionReadSnapshot, Option<EntryId>)> {
        self.load_projected(Some((max_entries, max_entry_bytes)))
    }

    fn load_projected(
        &self,
        recent: Option<(NonZeroUsize, usize)>,
    ) -> Result<(SessionReadSnapshot, Option<EntryId>)> {
        let snapshot = self.load_session_snapshot()?;
        let session_id = match &self.source {
            SessionReadSource::Persistent { id, .. } => Some(*id),
            SessionReadSource::Memory(_) => None,
        };
        let stats = compute_session_stats(&snapshot, session_id);
        let thinking_selection = persisted_thinking_selection(&snapshot)?;
        let agent_settings = persisted_session_settings(&snapshot)?;
        let model = persisted_model_selection(&snapshot)?
            .as_ref()
            .map(|selection| {
                model_info_value(
                    &selection.provider,
                    &selection.model_id,
                    selection.api.as_deref(),
                    None,
                )
            })
            .transpose()?;
        let branch = snapshot.active_branch()?;
        let page = recent
            .map(|(max_entries, max_entry_bytes)| {
                session_history::project_history_page(&branch, max_entries, max_entry_bytes)
            })
            .transpose()?;
        let projected_start = page
            .as_ref()
            .map_or(0, |page| branch.len() - page.entries.len());
        let mut message_count = 0;
        let mut messages = Vec::new();
        let mut goal = GoalState::default();
        let mut todos = TodoState::default();
        let mut plan = PlanState::default();
        let mut assistant_candidates = Vec::new();
        let mut excluded_entry_ids = std::collections::HashSet::new();

        for (index, entry) in branch.iter().enumerate() {
            match entry.kind.as_str() {
                "branch_summary" => {
                    message_count += 1;
                    if index < projected_start {
                        continue;
                    }
                    let summary = BranchSummaryData::from_entry(entry).with_context(|| {
                        format!("decode persisted branch summary entry {}", entry.id)
                    })?;
                    if summary.summary.trim().is_empty() {
                        continue;
                    }
                    messages.push(serde_json::json!({
                        "type": "branch_summary",
                        "payload": serde_json::to_value(summary)?,
                    }));
                }
                COMPACTION_ENTRY_KIND => {
                    message_count += 1;
                    if index < projected_start {
                        continue;
                    }
                    let message =
                        agent::compaction_entry_message(&entry.data).with_context(|| {
                            format!("decode persisted compaction entry {}", entry.id)
                        })?;
                    messages.push(serde_json::to_value(message)?);
                }
                "message" => {
                    message_count += 1;
                    if index < projected_start {
                        continue;
                    }
                    let message: model::Message = serde_json::from_value(entry.data.clone())
                        .with_context(|| {
                            format!("decode persisted conversation entry {}", entry.id)
                        })?;
                    if let model::Message::Assistant {
                        text, stop_reason, ..
                    } = &message
                    {
                        let trimmed = text.trim();
                        if stop_reason.as_deref() == Some("stop") || !trimmed.is_empty() {
                            assistant_candidates.push((
                                entry.id,
                                (!trimmed.is_empty()).then(|| trimmed.to_owned()),
                            ));
                        }
                    }
                    messages.push(serde_json::to_value(message)?);
                }
                "context_edit" => {
                    if let Some(entry_ids) =
                        entry.data.get("excludeEntryIds").and_then(Value::as_array)
                    {
                        for value in entry_ids {
                            let value = value.as_str().with_context(|| {
                                format!(
                                    "context edit entry {} has a non-string target ID",
                                    entry.id
                                )
                            })?;
                            excluded_entry_ids.insert(value.parse::<EntryId>().with_context(
                                || {
                                    format!(
                                        "context edit entry {} has an invalid target ID",
                                        entry.id
                                    )
                                },
                            )?);
                        }
                    }
                }
                "goal_state" => {
                    goal = serde_json::from_value(entry.data.clone()).with_context(|| {
                        format!("decode persisted goal state entry {}", entry.id)
                    })?;
                }
                "todo_state" => {
                    todos = serde_json::from_value(entry.data.clone()).with_context(|| {
                        format!("decode persisted TODO state entry {}", entry.id)
                    })?;
                }
                "plan_state" => {
                    plan = serde_json::from_value(entry.data.clone()).with_context(|| {
                        format!("decode persisted plan state entry {}", entry.id)
                    })?;
                }
                "codemode_store" => {
                    let _: codemode::StoreWrites = serde_json::from_value(entry.data.clone())
                        .with_context(|| {
                            format!("decode persisted CodeMode store entry {}", entry.id)
                        })?;
                }
                "thinking_level_change" | "model_change" | "agent_settings_change" | "label" => {}
                // Unknown entry kinds are retained on disk but ignored when
                // projecting a transcript, matching Pi's replay behavior.
                _ => {}
            }
        }
        let last_assistant_text = assistant_candidates
            .into_iter()
            .rev()
            .find(|(entry_id, _)| !excluded_entry_ids.contains(entry_id))
            .and_then(|(_, text)| text);
        let (entries, fork_messages, older_before) = match page {
            Some(page) => (
                page.entries,
                session_fork_messages(branch[projected_start..].iter().copied()),
                page.older_before,
            ),
            None => (
                snapshot
                    .entries
                    .iter()
                    .map(serde_json::to_value)
                    .collect::<std::result::Result<Vec<_>, _>>()?,
                session_fork_messages(&snapshot.entries),
                None,
            ),
        };
        let labels = snapshot
            .labels()
            .into_iter()
            .map(|(target, label)| (target.to_string(), label))
            .collect();
        let view = SessionReadSnapshot {
            session_id,
            session_name: snapshot.display_name().map(str::to_owned),
            message_count,
            stats,
            model,
            thinking_selection,
            auto_compaction_enabled: agent_settings.auto_compaction_enabled,
            auto_retry_enabled: agent_settings.auto_retry_enabled,
            goal: serde_json::to_value(goal)?,
            todos: serde_json::to_value(todos)?,
            plan: serde_json::to_value(plan)?,
            messages,
            fork_messages,
            entries,
            labels,
            tree: Vec::new(),
            active_leaf: snapshot.active_leaf.map(|leaf| leaf.to_string()),
            last_assistant_text,
        };
        Ok((view, older_before))
    }
}

fn session_fork_messages<'a>(
    entries: impl IntoIterator<Item = &'a vanora_session::SessionEntry>,
) -> Vec<Value> {
    let mut fork_messages = Vec::new();
    for entry in entries {
        if entry.kind != "message" {
            continue;
        }
        let Some(user) = model::user_entry_content(&entry.data) else {
            continue;
        };
        if user.rpc_bash {
            continue;
        }
        if user.text.is_some_and(|text| !text.is_empty()) || !user.images.is_empty() {
            fork_messages.push(serde_json::json!({
                "entryId": entry.id.to_string(),
                "text": user.text.unwrap_or_default(),
                "images": user.images,
            }));
        }
    }
    fork_messages
}

fn build_session_tree(
    entries: &[Value],
    order: SessionTreeOrder,
    max_json_depth: usize,
    mut encode_entry: impl FnMut(&Value) -> Value,
) -> Result<Vec<Value>> {
    let mut entry_indices = HashMap::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        if let Some(id) = entry.get("id").and_then(Value::as_str) {
            entry_indices.insert(id, index);
        }
    }
    let mut parents = Vec::with_capacity(entries.len());
    let mut depths = Vec::with_capacity(entries.len());
    let mut encoded = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let parent_id = entry.get("parent_id").and_then(Value::as_str);
        let entry_id = entry.get("id").and_then(Value::as_str);
        let parent = parent_id
            .filter(|parent| Some(*parent) != entry_id)
            .and_then(|parent| entry_indices.get(parent).copied())
            .filter(|parent| *parent < index);
        // Each node contributes an object and a children array. A root node
        // already sits inside the outer tree array.
        let depth = parent.map_or(2, |parent| depths[parent] + 2);
        let entry = encode_entry(entry);
        if max_json_depth != usize::MAX
            && (depth >= max_json_depth || !json_fits_depth(&entry, max_json_depth - depth))
        {
            anyhow::bail!(
                "session tree exceeds the nested JSON depth limit. Use get_entries for flat history."
            );
        }
        parents.push(parent);
        depths.push(depth);
        encoded.push(entry);
    }

    // Move each already-built subtree into its parent in one pass. Recursive
    // construction would reserialize the child at every ancestor.
    let mut children = vec![Vec::<(usize, Value)>::new(); entries.len()];
    let mut roots = Vec::new();
    for (index, entry) in encoded.into_iter().enumerate().rev() {
        let mut branch = std::mem::take(&mut children[index]);
        branch.reverse();
        if order == SessionTreeOrder::Timestamp {
            branch.sort_by_key(|(index, _)| {
                entries[*index]["created_at_ms"]
                    .as_u64()
                    .unwrap_or_default()
            });
        }
        let node = Value::Object(serde_json::Map::from_iter([
            ("entry".to_owned(), entry),
            (
                "children".to_owned(),
                Value::Array(branch.into_iter().map(|(_, node)| node).collect()),
            ),
        ]));
        match parents[index] {
            Some(parent) => children[parent].push((index, node)),
            None => roots.push(node),
        }
    }
    roots.reverse();
    Ok(roots)
}

fn attach_session_tree_labels(nodes: &mut [Value], labels: &HashMap<String, SessionEntryLabel>) {
    if labels.is_empty() {
        return;
    }
    let mut stack = nodes.iter_mut().collect::<Vec<_>>();
    while let Some(node) = stack.pop() {
        let label = node
            .get("entry")
            .and_then(|entry| entry.get("id"))
            .and_then(Value::as_str)
            .and_then(|id| labels.get(id))
            .cloned();
        if let Some(label) = label
            && let Some(object) = node.as_object_mut()
        {
            object.insert("label".to_owned(), Value::String(label.label));
            if let Some(timestamp) = pi_iso_timestamp(label.timestamp_ms) {
                object.insert("labelTimestamp".to_owned(), Value::String(timestamp));
            }
        }
        if let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) {
            stack.extend(children.iter_mut());
        }
    }
}

/// Format Unix milliseconds as JavaScript Date.toISOString() does, which is
/// Pi's SessionEntry timestamp representation. Values outside the JavaScript
/// Date range return `None`.
pub fn pi_iso_timestamp(timestamp_ms: u64) -> Option<String> {
    const DAY_MS: u64 = 86_400_000;
    const MAX_DATE_MS: u64 = 8_640_000_000_000_000;
    if timestamp_ms > MAX_DATE_MS {
        return None;
    }

    let days = (timestamp_ms / DAY_MS) as i64;
    let time_of_day = timestamp_ms % DAY_MS;
    let hour = time_of_day / 3_600_000;
    let minute = (time_of_day / 60_000) % 60;
    let second = (time_of_day / 1_000) % 60;
    let millisecond = time_of_day % 1_000;

    // Convert days since 1970-01-01 to the proleptic Gregorian calendar.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }

    let year = match year {
        0..=9_999 => format!("{year:04}"),
        year if year > 9_999 => format!("+{year:06}"),
        year => format!("-{:06}", 1 - year),
    };
    Some(format!(
        "{year}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millisecond:03}Z"
    ))
}

fn json_fits_depth(value: &Value, remaining: usize) -> bool {
    match value {
        Value::Array(values) => remaining
            .checked_sub(1)
            .is_some_and(|remaining| values.iter().all(|value| json_fits_depth(value, remaining))),
        Value::Object(object) => remaining.checked_sub(1).is_some_and(|remaining| {
            object
                .values()
                .all(|value| json_fits_depth(value, remaining))
        }),
        _ => true,
    }
}

pub(crate) fn legacy_permission_policy(mode: PermissionMode) -> PermissionPolicy {
    match mode {
        PermissionMode::Allow => PermissionPreset::Bypass.policy(),
        PermissionMode::Ask => PermissionPreset::Default.policy(),
        PermissionMode::ReadOnly => PermissionPreset::Plan.policy(),
    }
}

fn plan_system_prompt(base: &str, active: bool) -> String {
    if !active {
        return base.to_owned();
    }
    format!(
        "{base}\n\n<plan_mode>\nPlan mode is active. Investigate and produce a complete implementation plan. Do not edit files, run side-effecting commands, or change external state. When the plan is complete, call exit_plan_mode with the full plan so the user can approve, keep planning, or reject it.\n</plan_mode>"
    )
}

fn build_command_executor(
    tool_dir: &Path,
    sandbox_mode: SandboxMode,
    sandbox_active: &mut bool,
) -> Arc<dyn ToolCommandExecutor> {
    if sandbox_mode == SandboxMode::DangerFullAccess {
        return Arc::new(LocalToolCommandExecutor::default());
    }
    let Ok(mut config) = SandboxExecutorConfig::from_environment(tool_dir) else {
        return Arc::new(LocalToolCommandExecutor::default());
    };
    if !config.settings.enabled {
        return Arc::new(LocalToolCommandExecutor::default());
    }
    config.settings.mode = sandbox_mode;
    match SandboxCommandExecutor::with_config(config) {
        Ok(executor) => {
            *sandbox_active = true;
            Arc::new(executor)
        }
        Err(_) => Arc::new(LocalToolCommandExecutor::default()),
    }
}

fn plugin_notification(event: &AgentEvent) -> Option<(plugins::PluginEventName, Value)> {
    use plugins::PluginEventName as Event;
    Some(match event {
        AgentEvent::AgentStart => (Event::AgentStart, serde_json::json!({})),
        AgentEvent::AgentEnd => (Event::AgentEnd, serde_json::json!({})),
        AgentEvent::AgentSettled { aborted } => (
            Event::AgentSettled,
            serde_json::json!({ "aborted": aborted }),
        ),
        AgentEvent::TurnStart { turn } => (Event::TurnStart, serde_json::json!({ "turn": turn })),
        AgentEvent::TurnEnd {
            turn,
            tool_calls,
            stop_reason,
            usage,
            ..
        } => (
            Event::TurnEnd,
            serde_json::json!({
                "turn": turn,
                "toolCalls": tool_calls,
                "stopReason": stop_reason,
                "usage": usage,
            }),
        ),
        AgentEvent::MessageStart { message } => (
            Event::MessageStart,
            serde_json::json!({ "message": message }),
        ),
        AgentEvent::TextDelta { text } => {
            (Event::MessageUpdate, serde_json::json!({ "delta": text }))
        }
        AgentEvent::MessageEnd { message } => {
            (Event::MessageEnd, serde_json::json!({ "message": message }))
        }
        AgentEvent::ToolCallStart {
            id, name, input, ..
        } => (
            Event::ToolExecutionStart,
            serde_json::json!({
                "toolCallId": id,
                "toolName": name,
                "input": input,
            }),
        ),
        AgentEvent::ToolCallOutput {
            id,
            delta,
            truncated,
        } => (
            Event::ToolExecutionUpdate,
            serde_json::json!({
                "toolCallId": id,
                "delta": delta,
                "truncated": truncated,
            }),
        ),
        AgentEvent::ToolCallEnd {
            id,
            name,
            content,
            is_error,
            details,
            duration_ms,
        } => (
            Event::ToolExecutionEnd,
            serde_json::json!({
                "toolCallId": id,
                "toolName": name,
                "content": content,
                "isError": is_error,
                "details": details,
                "durationMs": duration_ms,
            }),
        ),
        _ => return None,
    })
}

impl AgentSession {
    /// Construct a new in-memory conversation using explicit credentials and settings.
    pub fn new(config: impl Into<SessionStartConfig>) -> Result<Self> {
        let SessionStartConfig {
            runtime: mut config,
            defaults,
        } = config.into();
        let configured_reasoning = config.request_options.reasoning;
        let thinking_selection = normalized_thinking_selection(
            config.thinking_selection,
            model_record_for_identity(config.provider.id(), &config.model)?.as_ref(),
        );
        apply_thinking_selection(
            &mut config.request_options,
            thinking_selection,
            configured_reasoning,
        );
        let tool_dir = config.tool_dir.canonicalize().with_context(|| {
            format!(
                "tool directory does not exist: {}",
                config.tool_dir.display()
            )
        })?;
        let tool_workspace = ToolWorkspace::local(&tool_dir)?;
        let mut permission_policy = match config.permission_preset {
            Some(preset) => preset.policy(),
            None => legacy_permission_policy(config.permission_mode),
        };
        let mut plan = PlanState::new();
        if config.permission_preset == Some(PermissionPreset::Plan) {
            // Leave plan mode back into the normal confined default, not into
            // the read-only policy that merely looks like plan mode.
            permission_policy = PermissionPreset::Default.policy();
            plan.activate(&mut permission_policy);
        }
        let permission_rules = PermissionRules::load_project(&tool_dir)?;
        let mut sandbox_active = false;
        let command_executor =
            build_command_executor(&tool_dir, permission_policy.sandbox, &mut sandbox_active);
        let permission = SessionPermissions {
            policy: permission_policy,
            plan,
            rules: permission_rules,
            sandbox_active,
        };
        let legacy_permission_mode = crate::tools::permission_mode_for_policy(permission_policy);
        config.permission_mode = legacy_permission_mode;
        let context_files_enabled = !config.no_context_files;
        let context_agent_dir = config
            .agent_user_dir
            .parent()
            .unwrap_or(&config.agent_user_dir)
            .to_path_buf();
        let custom_system_prompt = config.system_prompt.clone();
        let append_system_prompt = config.append_system_prompt.clone();
        let context_files = if context_files_enabled {
            context_files::load_project_context_files(&tool_dir, &context_agent_dir)
        } else {
            Vec::new()
        };
        let system_prompt = agent::build_system_prompt(
            custom_system_prompt.as_deref(),
            &append_system_prompt,
            &context_files,
        );
        let mut subagent_config = SubagentConfig::from_run_config(&config);
        subagent_config.system_prompt = system_prompt.clone();
        subagent_config.codemode_mode = defaults.codemode_mode;
        subagent_config.codemode_inline_budget = defaults.codemode_inline_budget;
        let provider = subagent_config.provider_client(None)?;
        let credential_type = session_credential_type(
            config.provider.id(),
            config.api_key_override.is_some(),
            None,
        )?;
        let read_snapshot = Arc::new(Mutex::new(empty_session_snapshot(session_metadata(
            &provider, defaults, None, &tool_dir,
        ))));
        let runtime_provider_overrides = HashMap::from([(
            config.provider.id().to_owned(),
            RuntimeProviderOverrides {
                api_key: config.api_key_override.clone(),
                base_url: config.base_url_override.clone(),
                google_cloud_project: config.google_cloud_project.clone(),
                google_cloud_location: config.google_cloud_location.clone(),
            },
        )]);
        subagent_config.provider_overrides = runtime_provider_overrides.clone();
        let mcp = mcp::McpClientManager::new(config.mcp, tool_dir.clone());
        let background_task_store = tool_dir
            .join(".vanora")
            .join("subagents")
            .join("tasks.json");
        let plugins =
            plugins::global_plugins().unwrap_or_else(|| Arc::new(plugins::PluginManager::empty()));
        let session = Self {
            provider,
            credential_type,
            tool_dir,
            system_prompt,
            context_files_enabled,
            context_agent_dir,
            custom_system_prompt,
            append_system_prompt,
            tool_workspace,
            command_executor,
            messages: Vec::new(),
            read_snapshot,
            compaction_active: Arc::new(AtomicBool::new(false)),
            retry_excluded_messages: std::collections::HashSet::new(),
            persistence: None,
            permission_mode: legacy_permission_mode,
            permission,
            tool_execution_mode: config.tool_execution_mode,
            interaction: None,
            goal: GoalState::default(),
            todos: TodoState::default(),
            codemode_store: codemode::CodeModeStore::default(),
            session_name: Arc::new(Mutex::new(SessionNameState::default())),
            session_allowed_tools: std::collections::HashSet::new(),
            subagent_config,
            runtime_provider_overrides,
            background_subagents: BackgroundSubagentManager::with_persistence(
                background_task_store,
            ),
            mid_convo_state: agent::MidConvoState::default(),
            request_options: config.request_options,
            configured_reasoning,
            thinking_selection,
            scoped_models: config.scoped_models,
            auto_compaction_enabled: defaults.auto_compaction_enabled,
            auto_retry_enabled: defaults.auto_retry_enabled,
            retry_policy: agent::RetryPolicy {
                max_retries: defaults.retry_max_retries,
                base_delay_ms: defaults.retry_base_delay_ms,
                max_agent_delay_ms: defaults.retry_max_agent_delay_ms,
            },
            compaction_settings: agent::CompactionSettings {
                reserve_tokens: defaults.compaction_reserve_tokens,
                keep_recent_tokens: defaults.compaction_keep_recent_tokens,
            },
            retry_control: RetryControlHandle::default(),
            bash_control: BashControlHandle::default(),
            queue: AgentQueueHandle::new(defaults),
            pending_switch: PendingSwitchHandle::default(),
            mcp,
            plugins: Arc::clone(&plugins),
            plugins_started: false,
            settings: None,
        };
        session.queue.set_plugins(plugins);
        session.persist_current_thinking_selection()?;
        Ok(session)
    }

    /// Process-wide plugin host shared by every session in this runtime.
    pub fn plugins(&self) -> &plugins::PluginManager {
        &self.plugins
    }

    /// Replace the process-wide plugin host (CLI/server inject a loaded manager).
    pub fn set_plugins(&mut self, plugins: Arc<plugins::PluginManager>) {
        self.queue.set_plugins(Arc::clone(&plugins));
        self.plugins = plugins;
        self.plugins_started = false;
    }

    /// Install settings used by plugin `ctx.settings.get`.
    pub fn set_settings(&mut self, settings: Arc<VanoraSettings>) {
        self.settings = Some(settings);
    }

    fn plugin_actions(&self, cancellation: &CancellationToken) -> Arc<plugins::PluginActions> {
        let session_id = self
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .id
            .to_string();
        let name = self
            .session_name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .name
            .clone();
        let (provider, _api, model_id) = self.provider.history_identity();
        let model = crate::model_catalog::find_model(provider, model_id)
            .map(|record| {
                serde_json::json!({
                    "provider": record.provider,
                    "id": record.id,
                    "name": record.name,
                    "contextWindow": record.context_window,
                    "maxTokens": record.max_output_tokens,
                    "reasoning": record.capabilities.reasoning,
                })
            })
            .unwrap_or_else(|| serde_json::json!({ "provider": provider, "id": model_id }));
        let thinking = match self.thinking_selection {
            ThinkingSelection::Unspecified => None,
            ThinkingSelection::Off => Some("off".to_owned()),
            ThinkingSelection::Level(level) => Some(format!("{level:?}").to_lowercase()),
        };
        let messages = self
            .messages
            .iter()
            .filter_map(|message| serde_json::to_value(message).ok())
            .collect::<Vec<_>>();
        Arc::new(plugins::PluginActions {
            session_info: serde_json::json!({
                "id": session_id,
                "cwd": self.tool_dir.to_string_lossy(),
                "name": name,
                "model": model,
                "thinkingLevel": thinking,
                "mode": "tui",
            }),
            session_messages: Arc::new(Mutex::new(messages)),
            session_entries: Arc::clone(&self.read_snapshot),
            model_info: model,
            settings: self.settings.clone(),
            workspace: self.tool_workspace.clone(),
            command_executor: Arc::clone(&self.command_executor),
            interaction: self.interaction.clone(),
            permissions: self.permission.clone(),
            allowed_tools: Mutex::new(self.session_allowed_tools.clone()),
            mcp: self.mcp.clone(),
            cancellation: cancellation.clone(),
            image_resize: self.provider.model_image_resize().cloned(),
        })
    }

    /// Refresh the provider routing ID used for cache keys, session affinity,
    /// continuation state, and strict-tool session memory. Persisted sessions use
    /// their durable ID; in-memory sessions keep the snapshot's generated ID.
    fn refresh_request_session_id(&mut self) {
        let session_id = self
            .persistence
            .as_ref()
            .map(|persistence| persistence.id.to_string())
            .unwrap_or_else(|| {
                self.read_snapshot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .id
                    .to_string()
            });
        self.request_options.session_id = Some(session_id.clone());
        self.subagent_config.request_options.session_id = Some(session_id);
    }

    fn apply_thinking_selection(&mut self, selection: ThinkingSelection) {
        self.thinking_selection = selection;
        apply_thinking_selection(
            &mut self.request_options,
            selection,
            self.configured_reasoning,
        );
        self.subagent_config.request_options.reasoning = self.request_options.reasoning;
    }

    fn persist_current_thinking_selection(&self) -> Result<()> {
        let Some(data) = thinking_selection_entry(self.thinking_selection) else {
            return Ok(());
        };
        append_session_entry(
            self.persistence.as_ref(),
            &self.read_snapshot,
            "thinking_level_change",
            data,
        )?;
        Ok(())
    }

    fn persist_agent_settings(&self, settings: AgentSettings) -> Result<()> {
        append_session_entry(
            self.persistence.as_ref(),
            &self.read_snapshot,
            "agent_settings_change",
            agent_settings_value(settings),
        )?;
        Ok(())
    }

    /// Return the explicitly selected reasoning level for the active session.
    /// `Unspecified` means the provider/model default is in effect.
    pub fn thinking_selection(&self) -> ThinkingSelection {
        self.thinking_selection
    }

    /// Whether automatic context compaction is enabled for this session.
    pub fn auto_compaction_enabled(&self) -> bool {
        self.auto_compaction_enabled
    }

    /// Whether automatic retries are enabled for this session.
    pub fn auto_retry_enabled(&self) -> bool {
        self.auto_retry_enabled
    }

    /// Enable or disable automatic context compaction for this session.
    pub fn set_auto_compaction_enabled(&mut self, enabled: bool) -> Result<()> {
        if self.queue.snapshot().running {
            anyhow::bail!("cannot set auto compaction while the session is running");
        }
        if self.auto_compaction_enabled == enabled {
            return Ok(());
        }
        let settings = AgentSettings {
            auto_compaction_enabled: enabled,
            auto_retry_enabled: self.auto_retry_enabled,
        };
        self.persist_agent_settings(settings)?;
        self.auto_compaction_enabled = enabled;
        Ok(())
    }

    /// Enable or disable automatic retries for this session.
    pub fn set_auto_retry_enabled(&mut self, enabled: bool) -> Result<()> {
        if self.queue.snapshot().running {
            anyhow::bail!("cannot set auto retry while the session is running");
        }
        if self.auto_retry_enabled == enabled {
            return Ok(());
        }
        let settings = AgentSettings {
            auto_compaction_enabled: self.auto_compaction_enabled,
            auto_retry_enabled: enabled,
        };
        self.persist_agent_settings(settings)?;
        self.auto_retry_enabled = enabled;
        Ok(())
    }

    /// Set reasoning effort for subsequent provider requests.
    ///
    /// When the session is idle this persists and applies the selection
    /// immediately. While a run is active the selection is validated and
    /// stored on the shared pending-switch slot; the agent applies it at the
    /// next turn boundary before building its provider request.
    pub fn set_thinking_selection(&mut self, selection: ThinkingSelection) -> Result<()> {
        if self.queue.snapshot().running {
            self.pending_switch.request_thinking(selection);
            return Ok(());
        }

        self.pending_switch.clear_thinking();
        let selection =
            normalized_thinking_selection(selection, self.current_model_record()?.as_ref());
        if self.thinking_selection == selection {
            return Ok(());
        }
        if let Some(data) = thinking_selection_entry(selection) {
            append_session_entry(
                self.persistence.as_ref(),
                &self.read_snapshot,
                "thinking_level_change",
                data,
            )?;
        }
        self.apply_thinking_selection(selection);
        Ok(())
    }

    async fn configured_model_snapshot(&self) -> Result<Vec<ConfiguredProviderModels>> {
        configured_model_snapshot(&self.runtime_provider_overrides).await
    }

    /// List the Pi-shaped chat models available to this session's credential
    /// snapshot, in provider registry order.
    pub async fn available_models(&self) -> Result<Vec<Value>> {
        self.configured_model_snapshot()
            .await?
            .into_iter()
            .flat_map(|provider| provider.models)
            .map(|model| model.to_pi_model_value().map_err(anyhow::Error::from))
            .collect()
    }

    /// Report Pi-shaped context usage for the next request.
    ///
    /// After a compaction the last assistant usage describes the context from
    /// before the checkpoint, so `tokens` and `percent` stay `null` until a
    /// later assistant response reports usage, matching Pi's `getContextUsage`.
    pub fn context_usage(&self) -> Option<Value> {
        let context_window = self.current_model_record().ok().flatten()?.context_window;
        if context_window == 0 {
            return None;
        }
        let identity = self.provider.history_identity();
        if let Some(index) = agent::context_checkpoint_index(&self.messages, identity) {
            let has_post_compaction_usage = self.messages[index.saturating_add(1)..]
                .iter()
                .any(|message| provider::estimate::assistant_context_tokens(message).is_some());
            if !has_post_compaction_usage {
                return Some(serde_json::json!({
                    "tokens": Value::Null,
                    "contextWindow": context_window,
                    "percent": Value::Null,
                }));
            }
        }
        let context =
            agent::context_projection(&self.messages, identity, &self.retry_excluded_messages);
        let tools = agent::current_model_tool_specs(
            &context,
            &self.mcp,
            Some(self.plugins.as_ref()),
            None,
            self.subagent_config.codemode_mode,
            self.subagent_config.codemode_inline_budget,
        )
        .ok()?;
        let tokens = provider::estimate::estimate_context_tokens(
            &context,
            &self.system_prompt_with_skills(),
            &tools,
        );
        let percent = tokens as f64 / context_window as f64 * 100.0;
        Some(serde_json::json!({
            "tokens": tokens,
            "contextWindow": context_window,
            "percent": percent,
        }))
    }

    /// Session statistics with the current context estimate attached.
    pub fn session_stats(&self) -> SessionStatsSnapshot {
        let (snapshot, session_id) = match &self.persistence {
            Some(persistence) => (
                persistence.store.load(persistence.id).unwrap_or_else(|_| {
                    self.read_snapshot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone()
                }),
                Some(persistence.id),
            ),
            None => (
                self.read_snapshot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
                None,
            ),
        };
        let mut stats = compute_session_stats(&snapshot, session_id);
        stats.context_usage = self.context_usage();
        stats
    }

    /// Cycle to the next authenticated model in Pi provider/model order.
    /// Returns the RPC payload, or `None` when there is no next model.
    pub async fn cycle_model(&mut self) -> Result<Option<Value>> {
        self.cycle_model_with_direction(ModelCycleDirection::Forward)
            .await
    }

    /// Cycle the active model forward or backward through the configured
    /// scoped list, or through every authenticated model when no scope is set.
    /// A scoped entry's pinned thinking level overrides the inherited level;
    /// otherwise the level is inherited and clamped to the selected model's
    /// supported levels. Both directions wrap.
    pub async fn cycle_model_with_direction(
        &mut self,
        direction: ModelCycleDirection,
    ) -> Result<Option<Value>> {
        if self.queue.snapshot().running {
            anyhow::bail!("cannot cycle model while the session is running");
        }
        let providers = self.configured_model_snapshot().await?;
        let (current_provider, _, current_model) = self.provider.history_identity();
        let is_scoped = !self.scoped_models.is_empty();
        let Some((provider_id, model_id, pinned_thinking_level)) = next_cycle_target(
            &providers,
            &self.scoped_models,
            current_provider,
            current_model,
            direction,
        ) else {
            return Ok(None);
        };
        let inherited_level = match self.thinking_selection {
            ThinkingSelection::Off => "off",
            ThinkingSelection::Level(level) => thinking_level_name(level),
            ThinkingSelection::Unspecified => self
                .configured_reasoning
                .or(self.request_options.reasoning)
                .map(thinking_level_name)
                .unwrap_or("medium"),
        };
        let requested_level = match pinned_thinking_level {
            Some(ThinkingSelection::Off) => "off".to_owned(),
            Some(ThinkingSelection::Level(level)) => thinking_level_name(level).to_owned(),
            Some(ThinkingSelection::Unspecified) | None => inherited_level.to_owned(),
        };
        let model = self.set_model(&provider_id, &model_id).await?;

        let levels = self.available_thinking_levels()?;
        let available: Vec<_> = levels.iter().map(String::as_str).collect();
        let thinking_level = clamp_thinking_level(&requested_level, &available);
        self.set_thinking_selection(thinking_selection_from_name(thinking_level))?;
        let thinking_level = self
            .request_options
            .reasoning
            .map(thinking_level_name)
            .unwrap_or("off");
        Ok(Some(serde_json::json!({
            "model": model,
            "thinkingLevel": thinking_level,
            "isScoped": is_scoped,
        })))
    }

    /// Return supported Pi thinking levels for the active model.
    pub fn available_thinking_levels(&self) -> Result<Vec<String>> {
        let levels = self
            .current_model_record()?
            .map(|model| supported_thinking_levels(&model))
            .unwrap_or_else(|| vec!["off"]);
        Ok(levels.into_iter().map(str::to_owned).collect())
    }

    /// Advance the active model's thinking level in Pi's supported-level order.
    /// Returns `None` when the model does not advertise reasoning support.
    pub fn cycle_thinking_level(&mut self) -> Result<Option<String>> {
        let model = self.current_model_record()?;
        let Some(next_level) = next_thinking_level(model.as_ref(), self.request_options.reasoning)
        else {
            return Ok(None);
        };
        self.set_thinking_selection(thinking_selection_from_name(next_level))?;
        Ok(Some(next_level.to_owned()))
    }

    fn current_model_record(&self) -> Result<Option<ModelRecord>> {
        let (provider_id, _, model_id) = self.provider.history_identity();
        model_record_for_identity(provider_id, model_id)
    }

    /// Switch subsequent requests to a configured chat model.
    ///
    /// When idle, the credential is resolved from the current Vanora/Pi
    /// provider auth sources each time. Only provider/model identity is written
    /// to the active session branch, and persistence succeeds before the runtime
    /// swaps its current provider client. While a run is active the validated
    /// request is queued for the next turn boundary instead of being persisted
    /// immediately.
    pub async fn set_model(&mut self, provider_id: &str, model_id: &str) -> Result<Value> {
        let queue = self.queue.snapshot();
        if queue.running {
            return self.pending_switch.request_model(provider_id, model_id);
        }
        if !queue.steering.is_empty() || !queue.follow_up.is_empty() {
            anyhow::bail!("cannot set model while the session is running");
        }

        self.pending_switch.clear_model();
        let mut switch = prepare_model_switch(
            provider_id,
            model_id,
            &self.request_options,
            self.thinking_selection,
            &self.runtime_provider_overrides,
            &self.subagent_config,
        )
        .await?;
        let effective_selection =
            normalized_thinking_selection(self.thinking_selection, Some(&switch.model));
        apply_thinking_selection(
            &mut switch.request_options,
            effective_selection,
            switch.configured_reasoning,
        );
        switch.subagent_config.request_options.reasoning = switch.request_options.reasoning;
        let identity = self.provider.history_identity();
        if identity.0 == switch.provider.id()
            && identity.1 == switch.api.as_str()
            && identity.2 == switch.model_id
        {
            if effective_selection != self.thinking_selection {
                self.set_thinking_selection(effective_selection)?;
            }
            return Ok(switch.model_value);
        }

        append_session_entry(
            self.persistence.as_ref(),
            &self.read_snapshot,
            "model_change",
            serde_json::json!({ "provider": switch.provider.id(), "modelId": switch.model_id }),
        )?;
        if effective_selection != self.thinking_selection
            && let Some(data) = thinking_selection_entry(effective_selection)
        {
            append_session_entry(
                self.persistence.as_ref(),
                &self.read_snapshot,
                "thinking_level_change",
                data,
            )?;
        }

        self.provider = switch.provider_client;
        self.subagent_config = switch.subagent_config;
        self.configured_reasoning = switch.configured_reasoning;
        self.request_options = switch.request_options;
        self.thinking_selection = effective_selection;
        self.credential_type = switch.credential_type;
        Ok(switch.model_value)
    }

    /// Return the Pi-shaped description of the model selected for this
    /// session's subsequent requests.
    pub fn model_info(&self) -> Result<Value> {
        let (provider, api, model) = self.provider.history_identity();
        model_info_value(provider, model, Some(api), self.credential_type.as_deref())
    }

    /// Models configured for Ctrl+P-style model cycling, in resolution order.
    /// An empty list means cycling uses every authenticated model.
    pub fn scoped_models(&self) -> &[ScopedModel] {
        &self.scoped_models
    }

    /// Replace the model scope used by cycling for this session.
    ///
    /// The new scope applies to the next cycle; an empty list restores the
    /// full authenticated model order.
    pub fn set_scoped_models(&mut self, models: Vec<ScopedModel>) {
        self.scoped_models = models;
    }

    /// Create a persistent conversation in the supplied Vanora session store.
    /// Provider credentials are never included in session metadata.
    pub fn create(config: impl Into<SessionStartConfig>, store: SessionStore) -> Result<Self> {
        Self::create_with_parent(config, store, None)
    }

    /// Create a persistent conversation and optionally record its parent
    /// session in the metadata.
    pub fn create_with_parent(
        config: impl Into<SessionStartConfig>,
        store: SessionStore,
        parent_session: Option<&str>,
    ) -> Result<Self> {
        Self::create_persisted(config.into(), store, parent_session, None)
    }

    /// Create a persistent conversation at a reserved ID. The initial
    /// thinking selection is committed with the session's creation.
    pub fn create_with_id(
        config: impl Into<SessionStartConfig>,
        store: SessionStore,
        id: SessionId,
    ) -> Result<Self> {
        Self::create_persisted(config.into(), store, None, Some(id))
    }

    fn create_persisted(
        config: SessionStartConfig,
        store: SessionStore,
        parent_session: Option<&str>,
        reserved_id: Option<SessionId>,
    ) -> Result<Self> {
        let defaults = config.defaults;
        let mut session = Self::new(config)?;
        let metadata = session_metadata(
            &session.provider,
            defaults,
            parent_session,
            &session.tool_dir,
        );
        let snapshot = match reserved_id {
            Some(id) => {
                let initial_entry = thinking_selection_entry(session.thinking_selection)
                    .map(|data| ("thinking_level_change".to_owned(), data));
                store.create_with_id(id, metadata, initial_entry)?
            }
            None => store.create(metadata)?,
        };
        let id = snapshot.id;
        session.persistence = Some(Persistence { store, id });
        session.sync_session_name_state(None);
        if reserved_id.is_none() {
            session.persist_current_thinking_selection()?;
        }
        Ok(session)
    }

    /// Resume the active branch of a persistent Vanora conversation.
    ///
    /// The session's recorded working directory replaces `config.tool_dir`
    /// unless the caller uses [`AgentSession::resume_with_tool_dir`]. Sessions
    /// written before working directories were recorded keep the current
    /// directory and emit a warning.
    pub fn resume(config: RunConfig, store: SessionStore, id: SessionId) -> Result<Self> {
        Self::resume_inner(config, store, id, false)
    }

    /// Resume a session while explicitly keeping the caller's tool directory.
    pub fn resume_with_tool_dir(
        config: RunConfig,
        store: SessionStore,
        id: SessionId,
    ) -> Result<Self> {
        Self::resume_inner(config, store, id, true)
    }

    fn resume_inner(
        mut config: RunConfig,
        store: SessionStore,
        id: SessionId,
        explicit_tool_dir: bool,
    ) -> Result<Self> {
        let snapshot = store.continue_active(id)?;
        apply_session_working_directory(&mut config, &snapshot, id, explicit_tool_dir);
        let session_name = snapshot.display_name().map(str::to_owned);
        let persisted_selection = persisted_thinking_selection(&snapshot)?;
        let requested_selection = config.thinking_selection;
        config.thinking_selection = match requested_selection {
            ThinkingSelection::Unspecified => persisted_selection,
            explicit => explicit,
        };
        let (messages, retry_excluded_messages, goal, todos, plan, codemode_store, settings) =
            decode_persisted_session(&snapshot)?;
        let resume_in_plan_preset = config.permission_preset == Some(PermissionPreset::Plan);

        let mut session = Self::new(config.with_session_defaults(settings))?;
        let selection_changed = requested_selection != ThinkingSelection::Unspecified
            && session.thinking_selection() != persisted_selection;
        session.messages = messages;
        session.retry_excluded_messages = retry_excluded_messages;
        session.goal = goal;
        session.todos = todos;
        session.permission.plan = plan;
        if session.permission.plan.is_active() {
            session.permission.policy = PermissionPreset::Plan.policy();
            session.permission_mode = PermissionMode::ReadOnly;
        } else if resume_in_plan_preset {
            session.permission.policy = PermissionPreset::Default.policy();
            session.permission_mode =
                crate::tools::permission_mode_for_policy(session.permission.policy);
        }
        session.codemode_store = codemode_store;
        session.persistence = Some(Persistence { store, id });
        session.sync_session_name_state(session_name);
        if selection_changed {
            session.persist_current_thinking_selection()?;
        }
        Ok(session)
    }

    /// Replace this conversation with a new empty session while preserving its
    /// provider, tool, and permission configuration. Persisted sessions are
    /// created in the same store and retain an optional parent reference.
    pub fn new_session(&mut self, parent_session: Option<&str>) -> Result<Option<SessionId>> {
        let queue = self.queue.snapshot();
        if queue.running {
            anyhow::bail!("cannot create a new session while its agent is running");
        }
        let active_background_tasks = self.background_subagents.active_count();
        if active_background_tasks > 0 {
            anyhow::bail!(
                "cannot create a new session while {active_background_tasks} background subagent task(s) are active; cancel them and wait for a terminal status first"
            );
        }

        let defaults = SessionDefaults {
            steering_mode: queue.steering_mode,
            follow_up_mode: queue.follow_up_mode,
            auto_compaction_enabled: self.auto_compaction_enabled,
            auto_retry_enabled: self.auto_retry_enabled,
            codemode_mode: self.subagent_config.codemode_mode,
            codemode_inline_budget: self.subagent_config.codemode_inline_budget,
            retry_max_retries: self.retry_policy.max_retries,
            retry_base_delay_ms: self.retry_policy.base_delay_ms,
            retry_max_agent_delay_ms: self.retry_policy.max_agent_delay_ms,
            compaction_reserve_tokens: self.compaction_settings.reserve_tokens,
            compaction_keep_recent_tokens: self.compaction_settings.keep_recent_tokens,
        };
        let metadata = session_metadata(&self.provider, defaults, parent_session, &self.tool_dir);
        let new_persistence = if let Some(persistence) = &self.persistence {
            let snapshot = persistence.store.create(metadata.clone())?;
            if let Some(data) = thinking_selection_entry(self.thinking_selection) {
                persistence
                    .store
                    .append(snapshot.id, "thinking_level_change", data)?;
            }
            Some(Persistence {
                store: persistence.store.clone(),
                id: snapshot.id,
            })
        } else {
            None
        };

        self.background_subagents.cancel_all();
        self.command_executor.reset_sessions();
        self.queue.clear_queue();
        self.messages.clear();
        self.retry_excluded_messages.clear();
        self.goal = GoalState::default();
        self.todos = TodoState::default();
        let mut policy = self.permission.policy;
        self.permission.plan.deactivate(&mut policy);
        self.permission.policy = policy;
        self.permission.plan = PlanState::default();
        self.permission_mode = crate::tools::permission_mode_for_policy(policy);
        self.codemode_store.clear();
        self.session_allowed_tools.clear();
        *self
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = empty_session_snapshot(metadata);
        self.persistence = new_persistence;
        self.sync_session_name_state(None);
        if self.persistence.is_none() {
            self.persist_current_thinking_selection()?;
        }
        Ok(self.persistence.as_ref().map(|persistence| persistence.id))
    }

    /// Fork this session into an independent persisted branch. The source
    /// session is unchanged and this agent continues from the new branch.
    pub async fn fork_session(
        &mut self,
        entry_id: Option<EntryId>,
        position: SessionForkPosition,
    ) -> Result<SessionForkResult> {
        if self.queue.snapshot().running {
            anyhow::bail!("cannot fork a session while its agent is running");
        }
        let (store, source_id) = self
            .persistence
            .as_ref()
            .map(|persistence| (persistence.store.clone(), persistence.id))
            .ok_or_else(|| anyhow::anyhow!("fork requires a persistent session"))?;
        let source = store.load(source_id)?;
        let (fork_at, selected_text, selected_images) = match (entry_id, position) {
            (Some(entry_id), SessionForkPosition::At) => {
                if source.entry(entry_id).is_none() {
                    anyhow::bail!("session entry {entry_id} was not found");
                }
                (Some(entry_id), None, Vec::new())
            }
            (Some(entry_id), SessionForkPosition::Before) => {
                let entry = source
                    .entry(entry_id)
                    .ok_or_else(|| anyhow::anyhow!("session entry {entry_id} was not found"))?;
                if entry.kind != "message" {
                    anyhow::bail!("fork-before requires a user message entry");
                }
                let user = model::user_entry_content(&entry.data)
                    .filter(|user| !user.rpc_bash)
                    .ok_or_else(|| anyhow::anyhow!("fork-before requires a user message entry"))?;
                let selected_images = user
                    .images
                    .iter()
                    .cloned()
                    .map(|image| {
                        serde_json::from_value::<ImageContent>(image).map_err(anyhow::Error::from)
                    })
                    .collect::<Result<Vec<_>>>()?;
                (
                    entry.parent_id,
                    user.text.map(str::to_owned),
                    selected_images,
                )
            }
            (None, SessionForkPosition::At) => (
                Some(
                    source
                        .active_leaf
                        .ok_or_else(|| anyhow::anyhow!("session has no active entry to clone"))?,
                ),
                None,
                Vec::new(),
            ),
            (None, SessionForkPosition::Before) => {
                anyhow::bail!("fork-before requires a user message entry")
            }
        };
        let branch = store.create_branch(source_id, fork_at)?;
        let branch_name = branch.display_name().map(str::to_owned);
        let branch_model = persisted_model_selection(&branch)?;
        let branch_thinking_selection = persisted_thinking_selection(&branch)?;
        let (messages, retry_excluded_messages, goal, todos, plan, codemode_store, settings) =
            decode_persisted_session(&branch)?;

        let switch = match branch_model {
            Some(selection) => {
                let identity = self.provider.history_identity();
                let same_identity = identity.0 == selection.provider
                    && identity.2 == selection.model_id
                    && selection.api.as_deref().is_none_or(|api| identity.1 == api);
                if same_identity {
                    None
                } else {
                    Some(
                        prepare_model_switch(
                            &selection.provider,
                            &selection.model_id,
                            &self.request_options,
                            branch_thinking_selection,
                            &self.runtime_provider_overrides,
                            &self.subagent_config,
                        )
                        .await?,
                    )
                }
            }
            None => None,
        };

        self.messages = messages;
        self.retry_excluded_messages = retry_excluded_messages;
        self.goal = goal;
        self.todos = todos;
        self.permission.plan = plan;
        if self.permission.plan.is_active() {
            self.permission.policy = PermissionPreset::Plan.policy();
            self.permission_mode = PermissionMode::ReadOnly;
        }
        self.codemode_store = codemode_store;
        self.auto_compaction_enabled = settings.auto_compaction_enabled;
        self.auto_retry_enabled = settings.auto_retry_enabled;
        self.retry_policy = agent::RetryPolicy {
            max_retries: settings.retry_max_retries,
            base_delay_ms: settings.retry_base_delay_ms,
            max_agent_delay_ms: settings.retry_max_agent_delay_ms,
        };
        self.compaction_settings = agent::CompactionSettings {
            reserve_tokens: settings.compaction_reserve_tokens,
            keep_recent_tokens: settings.compaction_keep_recent_tokens,
        };
        self.session_allowed_tools.clear();
        self.pending_switch.take();
        self.queue.clear_queue();
        self.queue.restore_modes(settings);
        self.mid_convo_state = agent::MidConvoState::default();
        self.persistence
            .as_mut()
            .expect("persistent session checked above")
            .id = branch.id;

        let effective_selection = match switch {
            Some(mut switch) => {
                let effective =
                    normalized_thinking_selection(branch_thinking_selection, Some(&switch.model));
                apply_thinking_selection(
                    &mut switch.request_options,
                    effective,
                    switch.configured_reasoning,
                );
                switch.subagent_config.request_options.reasoning = switch.request_options.reasoning;
                self.provider = switch.provider_client;
                self.subagent_config = switch.subagent_config;
                self.configured_reasoning = switch.configured_reasoning;
                self.request_options = switch.request_options;
                effective
            }
            None => normalized_thinking_selection(
                branch_thinking_selection,
                self.current_model_record()?.as_ref(),
            ),
        };
        self.apply_thinking_selection(effective_selection);
        if effective_selection != branch_thinking_selection
            && let Some(data) = thinking_selection_entry(effective_selection)
        {
            append_session_entry(
                self.persistence.as_ref(),
                &self.read_snapshot,
                "thinking_level_change",
                data,
            )?;
        }
        *self
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = store.load(branch.id)?;
        self.sync_session_name_state(branch_name);
        Ok(SessionForkResult {
            session_id: branch.id,
            selected_text,
            selected_images,
        })
    }

    fn active_session_snapshot(&self) -> Result<vanora_session::SessionSnapshot> {
        match &self.persistence {
            Some(persistence) => Ok(persistence.store.load(persistence.id)?),
            None => Ok(self
                .read_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()),
        }
    }

    fn apply_session_navigation(
        &mut self,
        leaf: Option<EntryId>,
        entries: Vec<(String, Value)>,
    ) -> Result<Vec<SessionEntry>> {
        if let Some(persistence) = &self.persistence {
            return Ok(persistence
                .store
                .apply_branch_navigation(persistence.id, leaf, entries)?);
        }
        let mut snapshot = self
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(snapshot.apply_branch_navigation(leaf, entries)?)
    }

    fn append_active_label(&mut self, target: EntryId, label: &str) -> Result<()> {
        if let Some(persistence) = &self.persistence {
            persistence
                .store
                .append_label_change(persistence.id, target, Some(label))?;
            return Ok(());
        }
        let mut snapshot = self
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        snapshot.append_label_change(target, Some(label))?;
        Ok(())
    }

    fn refresh_from_active_branch(&mut self) -> Result<()> {
        let snapshot = self.active_session_snapshot()?;
        let (messages, retry_excluded_messages, goal, todos, _plan, codemode_store, _settings) =
            decode_persisted_session(&snapshot)?;
        self.messages = messages;
        self.retry_excluded_messages = retry_excluded_messages;
        self.goal = goal;
        self.todos = todos;
        self.codemode_store = codemode_store;
        *self
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = snapshot;
        Ok(())
    }

    /// Navigate to another entry in the session tree, optionally summarizing
    /// the abandoned branch.
    ///
    /// This mirrors Pi's `AgentSession.navigateTree`. The session must be idle.
    /// Navigating to a user message installs its parent as the new leaf and
    /// returns the message text for the editor. Other targets become the new
    /// leaf. With `summarize`, a `branch_summary` entry is appended at the new
    /// leaf and records the abandoned leaf in `fromId`.
    pub async fn navigate_tree(
        &mut self,
        target: EntryId,
        options: NavigateTreeOptions,
    ) -> Result<NavigateTreeResult> {
        if self.queue.snapshot().running {
            anyhow::bail!(
                "Wait for the current response to finish before navigating the session tree."
            );
        }
        if self.compaction_active.load(Ordering::Acquire) {
            anyhow::bail!(
                "Wait for the current compaction or tree navigation to finish before navigating the session tree."
            );
        }

        let snapshot = self.active_session_snapshot()?;
        let old_leaf = snapshot.active_leaf;
        if old_leaf == Some(target) {
            return Ok(NavigateTreeResult::default());
        }
        let target_entry = snapshot
            .entry(target)
            .ok_or_else(|| anyhow::anyhow!("Entry {target} not found"))?;
        let target_user =
            model::user_entry_content(&target_entry.data).filter(|user| !user.rpc_bash);
        let (new_leaf, editor_text) = match target_user {
            Some(user) => (
                target_entry.parent_id,
                Some(user.text.unwrap_or_default().to_owned()),
            ),
            None => (Some(target), None),
        };

        let (entries_to_summarize, _common_ancestor) =
            agent::branch_summary::collect_entries_for_branch_summary(&snapshot, old_leaf, target)?;
        let generated = if options.summarize && !entries_to_summarize.is_empty() {
            let cancellation = CancellationToken::new();
            Some(
                agent::branch_summary::generate_branch_summary(
                    &self.provider,
                    &entries_to_summarize,
                    options.custom_instructions.as_deref(),
                    options.replace_instructions,
                    &cancellation,
                    &self.request_options,
                    self.auto_retry_enabled,
                    self.retry_policy,
                )
                .await?,
            )
        } else {
            None
        };

        let summary_entry = if let Some(generated) = generated {
            let data = BranchSummaryData {
                from_id: old_leaf.map_or_else(|| "root".to_owned(), |leaf| leaf.to_string()),
                summary: generated.summary,
                details: Some(generated.details),
                usage: generated
                    .usage
                    .as_ref()
                    .map(serde_json::to_value)
                    .transpose()?,
                from_hook: None,
            };
            let appended = self.apply_session_navigation(
                new_leaf,
                vec![(
                    BRANCH_SUMMARY_ENTRY_KIND.to_owned(),
                    serde_json::to_value(data)?,
                )],
            )?;
            let summary_entry = appended
                .into_iter()
                .next()
                .context("branch summary entry was not persisted")?;
            if options
                .label
                .as_deref()
                .is_some_and(|label| !label.is_empty())
            {
                self.append_active_label(
                    summary_entry.id,
                    options.label.as_deref().unwrap_or_default(),
                )?;
            }
            Some(summary_entry)
        } else {
            self.apply_session_navigation(new_leaf, Vec::new())?;
            if options
                .label
                .as_deref()
                .is_some_and(|label| !label.is_empty())
            {
                self.append_active_label(target, options.label.as_deref().unwrap_or_default())?;
            }
            None
        };
        self.refresh_from_active_branch()?;
        Ok(NavigateTreeResult {
            editor_text,
            summary_entry,
        })
    }

    /// Return this conversation's persistent ID, if it was created or resumed
    /// with a session store.
    pub fn session_id(&self) -> Option<SessionId> {
        self.persistence.as_ref().map(|persistence| persistence.id)
    }

    /// Return this session's optional display name.
    pub fn session_name(&self) -> Option<String> {
        self.session_name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .name
            .clone()
    }

    /// Set this session's display name and persist it when this session has a
    /// session store.
    pub fn set_session_name(&self, name: &str) -> Result<()> {
        self.session_name_control_handle().set(name)
    }

    /// Set or clear a Pi-compatible label on an entry in the active branch.
    ///
    /// The label change is appended as a `label` entry and persisted when this
    /// session has a store. Passing `None` (or an empty label) clears the
    /// resolved label, matching Pi's `appendLabelChange`.
    pub fn set_entry_label(&mut self, target: EntryId, label: Option<String>) -> Result<()> {
        let snapshot = match &self.persistence {
            Some(persistence) => persistence.store.load(persistence.id)?,
            None => self
                .read_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        };
        if !snapshot
            .active_branch()?
            .iter()
            .any(|entry| entry.id == target)
        {
            anyhow::bail!("session entry {target} is not on the active branch");
        }

        let mut data = serde_json::json!({ "targetId": target.to_string() });
        if let Some(label) = label {
            data["label"] = Value::String(label);
        }
        append_session_entry(
            self.persistence.as_ref(),
            &self.read_snapshot,
            "label",
            data,
        )?;
        if let Some(persistence) = &self.persistence {
            *self
                .read_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                persistence.store.load(persistence.id)?;
        }
        Ok(())
    }

    /// Return cloneable control for a frontend that may change the session
    /// name while the agent is borrowed by an active operation.
    pub fn session_name_control_handle(&self) -> SessionNameHandle {
        SessionNameHandle {
            state: Arc::clone(&self.session_name),
            read_snapshot: Arc::clone(&self.read_snapshot),
        }
    }

    fn sync_session_name_state(&self, name: Option<String>) {
        let mut state = self
            .session_name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.name = name;
        state.persistence = self
            .persistence
            .as_ref()
            .map(|persistence| (persistence.store.clone(), persistence.id));
    }

    /// Return a reader for the latest session state. The returned handle
    /// remains usable while the agent runs, including when history is in memory.
    pub fn session_read_handle(&self) -> Option<SessionReadHandle> {
        let source = self
            .persistence
            .as_ref()
            .map(|persistence| SessionReadSource::Persistent {
                store: persistence.store.clone(),
                id: persistence.id,
            })
            .unwrap_or_else(|| SessionReadSource::Memory(Arc::clone(&self.read_snapshot)));
        Some(SessionReadHandle {
            source,
            working_directory: self.tool_dir.clone(),
            compaction_active: Arc::clone(&self.compaction_active),
        })
    }

    /// Return cloneable control for cancelling a pending retry delay.
    pub fn retry_control_handle(&self) -> RetryControlHandle {
        self.retry_control.clone()
    }

    /// Return cloneable control for aborting a currently running direct RPC
    /// bash command.
    pub fn bash_control_handle(&self) -> BashControlHandle {
        self.bash_control.clone()
    }

    /// Return a cloneable executor for direct RPC bash commands. Unlike the
    /// session methods, this handle can run while a prompt owns `&mut self`.
    pub fn rpc_bash_execution_handle(&self) -> RpcBashExecutionHandle {
        let call = crate::model::ToolCall {
            id: "rpc-bash".to_owned(),
            name: "bash".to_owned(),
            input: serde_json::json!({"command": ""}),
            arguments_error: None,
        };
        let boundary = if self.permission.sandbox_active {
            Boundary::InsideSandbox
        } else {
            Boundary::SandboxUnavailable
        };
        let permission_call = PermissionCall::new(&call.name, &call.input);
        let decision = decide(
            &permission_call,
            &PermissionContext::new(self.permission.policy, boundary, &self.permission.rules)
                .with_plan_active(self.permission.plan.is_active()),
        );
        let denied = (decision.action != RuleAction::Allow).then(|| {
            format!(
                "{}; use the bash tool when an approval is required",
                decision.reason
            )
        });
        RpcBashExecutionHandle {
            tool_dir: self.tool_dir.clone(),
            command_executor: Arc::clone(&self.command_executor),
            control: self.bash_control.clone(),
            denied,
            permissions: self.permission.clone(),
        }
    }

    /// Persist completed direct RPC bash results that finished while a
    /// frontend was using a cloneable execution handle.
    pub fn flush_rpc_bash_results<F>(&mut self, sink: &mut F) -> Result<usize>
    where
        F: FnMut(AgentEvent) -> Result<()>,
    {
        let completed = self.bash_control.take_completed();
        let count = completed.len();
        for result in completed {
            self.record_rpc_bash_result(result, sink)?;
        }
        Ok(count)
    }

    fn record_rpc_bash_result<F>(
        &mut self,
        completed: PendingRpcBashResult,
        sink: &mut F,
    ) -> Result<()>
    where
        F: FnMut(AgentEvent) -> Result<()>,
    {
        persist_rpc_bash_result(
            completed,
            &mut self.messages,
            &mut self.retry_excluded_messages,
            self.persistence.as_ref(),
            &self.read_snapshot,
            sink,
        )
    }

    /// Execute one direct RPC bash command, persist its result in the active
    /// conversation, and stream output chunks to the caller.
    pub async fn execute_bash_rpc<F, E>(
        &mut self,
        command: &str,
        exclude_from_context: bool,
        on_output: &mut F,
        sink: &mut E,
    ) -> Result<BashExecutionResult>
    where
        F: FnMut(&str) -> Result<()> + Send,
        E: FnMut(AgentEvent) -> Result<()> + Send,
    {
        let execution = self.rpc_bash_execution_handle();
        let result = execution
            .start(command.to_owned(), exclude_from_context)
            .execute(on_output)
            .await?;
        self.record_rpc_bash_result(
            PendingRpcBashResult {
                command: command.to_owned(),
                exclude_from_context,
                result: result.clone(),
            },
            sink,
        )?;
        Ok(result)
    }

    /// Attach a frontend that can answer `ask` and permission requests.
    /// Without one, those requests fail closed and are returned to the model
    /// as tool errors.
    pub fn set_interaction_client(&mut self, client: InteractionClient) {
        self.interaction = Some(client);
    }

    /// Detach the interaction frontend. Any subsequent user or permission
    /// request fails closed.
    pub fn clear_interaction_client(&mut self) {
        self.interaction = None;
    }

    /// Replace the filesystem used by the built-in read, write, and edit tools.
    ///
    /// The configured tool directory is still used as the process working
    /// directory for bash and as the parent scope for native subagents. The
    /// supplied workspace must refer to the same logical working directory.
    pub fn set_tool_workspace(&mut self, mut workspace: ToolWorkspace) {
        workspace.set_skill_catalog(self.queue.prompt_resources().skills);
        self.tool_workspace = workspace;
    }

    /// Replace the executor used by the built-in bash and process tools.
    ///
    /// The executor may run processes locally or through a headless runtime.
    /// Pi's bash output formatting remains in the shared core.
    pub fn set_tool_command_executor(&mut self, executor: Arc<dyn ToolCommandExecutor>) {
        self.command_executor = executor;
    }

    /// Return the current plan-mode state.
    pub fn plan_state(&self) -> &PlanState {
        &self.permission.plan
    }

    /// Return the current two-axis permission policy.
    pub fn permission_policy(&self) -> PermissionPolicy {
        self.permission.policy
    }

    /// Apply a frontend-requested plan-mode mutation outside a model turn.
    ///
    /// `/plan` enters read-only planning; `/plan off` leaves it. The
    /// `exit_plan_mode` tool is the only path that presents a plan for
    /// approval, so this method never silently adopts a plan.
    pub fn apply_plan_action(&mut self, input: &serde_json::Value) -> Result<PlanState> {
        let action = input
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let plan_text = input
            .get("plan")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|plan| !plan.is_empty())
            .map(str::to_owned);
        let previous_plan = self.permission.plan.clone();
        let previous_policy = self.permission.policy;
        let previous_mode = self.permission_mode;
        let changed = match action {
            "on" | "enter" | "start" => {
                if !self.permission.plan.is_active() {
                    self.permission.plan.activate(&mut self.permission.policy);
                }
                if let Some(plan) = plan_text {
                    self.permission.plan.set_plan(plan);
                }
                true
            }
            "off" | "exit" | "stop" => {
                if self.permission.plan.is_active() {
                    self.permission.plan.deactivate(&mut self.permission.policy);
                }
                true
            }
            "set" | "update" => {
                if !self.permission.plan.is_active() {
                    bail!("plan mode is not active; run /plan on first");
                }
                let plan = plan_text.context("plan text must not be empty")?;
                self.permission.plan.set_plan(plan);
                true
            }
            "status" | "" => false,
            other => bail!("unknown plan action {other:?}; expected on, off, set, or status"),
        };
        if self.permission.plan.is_active() {
            self.permission_mode = PermissionMode::ReadOnly;
        } else {
            self.permission_mode = crate::tools::permission_mode_for_policy(self.permission.policy);
        }
        if changed
            && let Err(error) = append_session_entry(
                self.persistence.as_ref(),
                &self.read_snapshot,
                "plan_state",
                serde_json::to_value(&self.permission.plan)?,
            )
        {
            self.permission.plan = previous_plan;
            self.permission.policy = previous_policy;
            self.permission_mode = previous_mode;
            return Err(error.context("could not persist plan state"));
        }
        Ok(self.permission.plan.clone())
    }

    /// Return the serializable current goal state.
    pub fn goal_state(&self) -> &GoalState {
        &self.goal
    }

    /// Apply a frontend-requested goal mutation outside a model turn.
    ///
    /// The frontend `/goal` command uses this instead of calling the `goal`
    /// tool, so a user-driven change persists exactly like a tool-driven one.
    /// Codex names the objective `objective`; that key is accepted as an alias
    /// for Vanora's `title` so the command surface stays aligned.
    ///
    /// Like Codex's goal command, creating a goal refuses while an unfinished
    /// goal exists: only a completed goal can be replaced. `edit` changes the
    /// objective of the current goal and keeps its identity and status.
    pub fn apply_goal_action(&mut self, input: &serde_json::Value) -> Result<GoalActionResult> {
        let mut input = input.clone();
        let object = input
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("goal action must be a JSON object"))?;
        if !object.contains_key("title")
            && let Some(objective) = object.get("objective").cloned()
        {
            object.insert("title".to_owned(), objective);
        }
        object.remove("objective");
        let action = input
            .get("action")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();

        let previous = self.goal.clone();
        let message = match action.as_str() {
            "set" => {
                if self
                    .goal
                    .current()
                    .is_some_and(|goal| goal.status != GoalStatus::Completed)
                {
                    anyhow::bail!(
                        "cannot create a new goal because this session has an unfinished goal; complete the existing goal first, or use /goal edit to change the objective"
                    );
                }
                self.goal.execute(&input)?
            }
            "edit" => {
                let title = input
                    .get("title")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|title| !title.is_empty())
                    .ok_or_else(|| anyhow::anyhow!("goal objective must not be empty"))?
                    .to_owned();
                let goal = self
                    .goal
                    .goal
                    .as_mut()
                    .ok_or_else(|| anyhow::anyhow!("cannot edit: no current goal"))?;
                goal.title = title.clone();
                format!("Goal #{} objective updated: {title}", goal.id)
            }
            _ => self.goal.execute(&input)?,
        };
        if self.goal != previous
            && let Err(error) = append_session_entry(
                self.persistence.as_ref(),
                &self.read_snapshot,
                "goal_state",
                serde_json::to_value(&self.goal)?,
            )
        {
            self.goal = previous;
            return Err(error.context("could not persist goal state"));
        }
        Ok(GoalActionResult {
            message,
            goal: self.goal.clone(),
        })
    }

    /// Return this conversation's serializable TODO list.
    pub fn todo_state(&self) -> &TodoState {
        &self.todos
    }

    /// Return cloneable queue, cancellation, and idle controls for this
    /// session. A frontend can retain this handle while another task owns the
    /// mutable `AgentSession` and runs prompts.
    pub fn queue_handle(&self) -> AgentQueueHandle {
        self.queue.clone()
    }

    /// Return a cloneable slot for model/thinking switches requested while a
    /// run owns the mutable session. The agent applies them at its next turn
    /// boundary before building a provider request.
    pub fn pending_switch_handle(&self) -> PendingSwitchHandle {
        self.pending_switch.clone()
    }

    /// Configure resources for future user prompts and queued commands.
    pub fn set_prompt_templates(&mut self, templates: Arc<PromptTemplates>) {
        self.queue
            .0
            .prompt_resources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .templates = templates;
    }

    /// Configure the skill commands and catalog used by the headless agent.
    pub fn set_skill_catalog(&mut self, skills: Arc<SkillCatalog>) {
        self.tool_workspace.set_skill_catalog(Arc::clone(&skills));
        self.queue
            .0
            .prompt_resources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .skills = skills;
    }

    fn system_prompt_with_skills(&self) -> String {
        let mut prompt = self.system_prompt.clone();
        if self.tool_workspace.has_local_skill_reader() {
            self.queue
                .prompt_resources()
                .skills
                .append_to_system_prompt(&mut prompt);
        }
        prompt
    }

    /// Re-read AGENTS.md/CLAUDE.md context files and rebuild the base system
    /// prompt with the same construction-time inputs.
    ///
    /// Provider settings, model selection, session history, and persistence are
    /// left untouched. Returns whether the rebuilt prompt changed. Skill
    /// commands remain appended by the next prompt through the normal prompt
    /// composition path.
    pub fn reload_context_files(&mut self) -> Result<bool> {
        if !self.context_files_enabled {
            return Ok(false);
        }
        let context_files =
            context_files::load_project_context_files(&self.tool_dir, &self.context_agent_dir);
        let system_prompt = agent::build_system_prompt(
            self.custom_system_prompt.as_deref(),
            &self.append_system_prompt,
            &context_files,
        );
        if system_prompt == self.system_prompt {
            return Ok(false);
        }
        self.system_prompt = system_prompt.clone();
        self.subagent_config.system_prompt = system_prompt;
        Ok(true)
    }

    /// Submit one prompt while retaining prior turns in this conversation.
    pub async fn prompt<F>(&mut self, prompt: String, sink: &mut F) -> Result<()>
    where
        F: FnMut(AgentEvent) -> Result<()>,
    {
        self.prompt_with_images(prompt, Vec::new(), sink).await
    }

    /// Submit a text-and-image prompt while retaining prior turns.
    pub async fn prompt_with_images<F>(
        &mut self,
        prompt: String,
        images: Vec<ImageContent>,
        sink: &mut F,
    ) -> Result<()>
    where
        F: FnMut(AgentEvent) -> Result<()>,
    {
        let cancellation = CancellationToken::new();
        self.prompt_with_images_with_cancel(prompt, images, &cancellation, sink)
            .await
    }

    /// Submit a text-and-raw-image prompt. Attachments are resized for the
    /// currently selected model before they are persisted in the transcript.
    pub async fn prompt_with_raw_images<F>(
        &mut self,
        prompt: String,
        images: Vec<RawImageContent>,
        sink: &mut F,
    ) -> Result<()>
    where
        F: FnMut(AgentEvent) -> Result<()>,
    {
        let cancellation = CancellationToken::new();
        self.prompt_with_raw_images_with_cancel(prompt, images, &cancellation, sink)
            .await
    }

    /// Submit one prompt and report that it started immediately. Concurrent
    /// submissions should use the session's [`AgentQueueHandle`] and specify a
    /// steering or follow-up behavior.
    pub async fn prompt_with_disposition<F>(
        &mut self,
        prompt: String,
        sink: &mut F,
    ) -> Result<PromptDisposition>
    where
        F: FnMut(AgentEvent) -> Result<()>,
    {
        self.prompt(prompt, sink).await?;
        Ok(PromptDisposition::Started)
    }

    /// Submit one prompt that can be cancelled through a shared token.
    /// User cancellation records the interrupted assistant turn and returns
    /// `Ok(())`. An available partial completion emits `TurnEnd`; cancellation
    /// before any completion emits `AgentCancelled`.
    pub async fn prompt_with_cancel<F>(
        &mut self,
        prompt: String,
        cancellation: &CancellationToken,
        sink: &mut F,
    ) -> Result<()>
    where
        F: FnMut(AgentEvent) -> Result<()>,
    {
        self.prompt_with_images_with_cancel(prompt, Vec::new(), cancellation, sink)
            .await
    }

    async fn apply_input_hook(&self, text: String) -> Result<Option<String>> {
        if self.plugins.is_empty() {
            return Ok(Some(text));
        }
        let session_id = self
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .id
            .to_string();
        let mut payload = serde_json::json!({
            "text": text,
            "source": "interactive",
        });
        let actions = self.plugin_actions(&CancellationToken::new());
        self.plugins
            .bus_with_actions(Some(actions))
            .input(&mut payload, &self.tool_dir, &session_id)
            .await?;
        if payload.get("action").and_then(Value::as_str) == Some("handled") {
            return Ok(None);
        }
        Ok(Some(
            payload
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        ))
    }

    async fn apply_before_agent_start(
        &self,
        prompt: &str,
        system_prompt: String,
    ) -> Result<String> {
        if self.plugins.is_empty() {
            return Ok(system_prompt);
        }
        let session_id = self
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .id
            .to_string();
        let actions = self.plugin_actions(&CancellationToken::new());
        let appended = self
            .plugins
            .bus_with_actions(Some(actions))
            .before_agent_start(prompt, &system_prompt, &self.tool_dir, &session_id)
            .await?;
        if appended.is_empty() {
            Ok(system_prompt)
        } else {
            Ok(format!("{system_prompt}\n\n{appended}"))
        }
    }

    async fn try_plugin_command(&self, prompt: String) -> Result<Option<String>> {
        let trimmed = prompt.trim_start();
        let Some(rest) = trimmed.strip_prefix('/') else {
            return Ok(Some(prompt));
        };
        let mut parts = rest.splitn(2, |character: char| character.is_whitespace());
        let name = parts.next().unwrap_or_default().trim();
        let args = parts.next().unwrap_or_default().trim();
        if name.is_empty() || !self.plugins.commands().any(|command| command.name == name) {
            return Ok(Some(prompt));
        }

        let session_id = self
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .id
            .to_string();
        let actions = self.plugin_actions(&CancellationToken::new());
        match self
            .plugins
            .execute_command_with_actions(name, args, &self.tool_dir, &session_id, Some(actions))
            .await
        {
            Ok(outcome) => Ok(outcome.prompt),
            Err(error) => {
                eprintln!("vanora: plugin command {name} failed: {error}");
                Ok(None)
            }
        }
    }

    /// Notify plugins that this session is closing. The process-wide manager
    /// stays alive for other sessions.
    pub async fn shutdown_plugins(&mut self) {
        if !self.plugins_started || self.plugins.is_empty() {
            return;
        }
        let session_id = self
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .id
            .to_string();
        let actions = self.plugin_actions(&CancellationToken::new());
        self.plugins
            .bus_with_actions(Some(actions))
            .session_event(
                plugins::PluginEventName::SessionShutdown,
                serde_json::json!({ "reason": "quit" }),
                &self.tool_dir,
                &session_id,
            )
            .await;
        self.plugins_started = false;
    }

    /// Submit a text-and-image prompt that can be cancelled through a shared
    /// token. Cancellation records the interrupted turn before returning.
    pub async fn prompt_with_images_with_cancel<F>(
        &mut self,
        prompt: String,
        images: Vec<ImageContent>,
        cancellation: &CancellationToken,
        sink: &mut F,
    ) -> Result<()>
    where
        F: FnMut(AgentEvent) -> Result<()>,
    {
        let Some(prompt) = self.try_plugin_command(prompt).await? else {
            return Ok(());
        };
        let Some(prompt) = self.apply_input_hook(prompt).await? else {
            return Ok(());
        };
        let _run = self
            .queue
            .start(QueueRunState::Prompt, cancellation.clone())?;
        let prompt = self.queue.expand_prompt(prompt)?;
        self.run_prepared_prompt(prompt, images, cancellation, sink)
            .await
    }

    async fn run_prepared_prompt<F>(
        &mut self,
        prompt: String,
        images: Vec<ImageContent>,
        cancellation: &CancellationToken,
        sink: &mut F,
    ) -> Result<()>
    where
        F: FnMut(AgentEvent) -> Result<()>,
    {
        self.refresh_request_session_id();
        let session_id = self
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .id
            .to_string();
        self.subagent_config.request_options = self.request_options.clone();
        self.subagent_config.provider_overrides = self.runtime_provider_overrides.clone();
        let queue = self.queue.clone();
        let plugin_actions = self.plugin_actions(cancellation);
        self.queue.set_plugin_context(
            Arc::clone(&self.plugins),
            self.tool_dir.clone(),
            session_id.clone(),
            Some(Arc::clone(&plugin_actions)),
        );
        if !self.plugins_started && !self.plugins.is_empty() {
            self.plugins
                .bus_with_actions(Some(Arc::clone(&plugin_actions)))
                .session_event(
                    plugins::PluginEventName::SessionStart,
                    serde_json::json!({
                        "reason": "startup",
                        "sessionId": session_id,
                        "cwd": self.tool_dir.to_string_lossy(),
                    }),
                    &self.tool_dir,
                    &session_id,
                )
                .await;
            self.plugins_started = true;
        }
        let system_prompt = self.system_prompt_with_skills();
        let system_prompt = self
            .apply_before_agent_start(&prompt, system_prompt)
            .await?;
        self.subagent_config.system_prompt = system_prompt.clone();
        let retry_control = self.retry_control.clone();
        let retry_policy = self.retry_policy;
        let compaction_settings = self.compaction_settings;
        let sink_failed = AtomicBool::new(false);
        let pass_open = AtomicBool::new(false);
        let turn_finished = AtomicBool::new(false);
        let assistant_message_open = AtomicBool::new(false);
        let assistant_text = Mutex::new(String::new());
        let current_turn = AtomicUsize::new(1);
        let notification_plugins = Arc::clone(&self.plugins);
        let notification_actions = Arc::clone(&plugin_actions);
        let notification_cwd = self.tool_dir.clone();
        let notification_session_id = session_id.clone();
        let mut tracked_sink = |event| {
            if let Some((name, payload)) = plugin_notification(&event) {
                let plugins = Arc::clone(&notification_plugins);
                let actions = Arc::clone(&notification_actions);
                let cwd = notification_cwd.clone();
                let session_id = notification_session_id.clone();
                tokio::spawn(async move {
                    plugins
                        .bus_with_actions(Some(actions))
                        .session_event(name, payload, &cwd, &session_id)
                        .await;
                });
            }
            match &event {
                AgentEvent::AgentStart => {
                    if !pass_open.load(Ordering::Relaxed) {
                        current_turn.store(1, Ordering::Relaxed);
                    }
                    pass_open.store(true, Ordering::Relaxed);
                }
                AgentEvent::TurnStart { turn } => {
                    current_turn.store(*turn, Ordering::Relaxed);
                    turn_finished.store(false, Ordering::Relaxed);
                }
                AgentEvent::TurnEnd { turn, .. } => {
                    current_turn.store((*turn).saturating_add(1), Ordering::Relaxed);
                    turn_finished.store(true, Ordering::Relaxed);
                }
                AgentEvent::MessageStart { message }
                    if message.get("role").and_then(Value::as_str) == Some("assistant") =>
                {
                    assistant_message_open.store(true, Ordering::Relaxed);
                    assistant_text
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clear();
                }
                AgentEvent::MessageEnd { message }
                    if message.get("role").and_then(Value::as_str) == Some("assistant") =>
                {
                    assistant_message_open.store(false, Ordering::Relaxed);
                    assistant_text
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clear();
                }
                AgentEvent::TextDelta { text }
                    if assistant_message_open.load(Ordering::Relaxed) =>
                {
                    assistant_text
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push_str(text);
                }
                AgentEvent::AgentEnd => pass_open.store(false, Ordering::Relaxed),
                _ => {}
            }
            let result = sink(event);
            if result.is_err() {
                sink_failed.store(true, Ordering::Relaxed);
            }
            result
        };
        let result = async {
            let Self {
                provider,
                credential_type,
                tool_dir,
                tool_workspace,
                command_executor,
                messages,
                read_snapshot,
                compaction_active,
                retry_excluded_messages,
                persistence,
                permission_mode,
                permission,
                tool_execution_mode,
                interaction,
                goal,
                todos,
                codemode_store,
                session_allowed_tools,
                mcp,
                subagent_config,
                background_subagents,
                request_options,
                configured_reasoning,
                thinking_selection,
                runtime_provider_overrides,
                scoped_models,
                auto_compaction_enabled,
                auto_retry_enabled,
                pending_switch,
                bash_control,
                ..
            } = self;
            tracked_sink(AgentEvent::AgentStart)?;
            // MCP startup can spend up to the configured timeout per server.
            // Keep abort responsive during that setup, then let the normal
            // cancelled prompt path persist the user input and close events.
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {},
                result = mcp.connect(*permission_mode, interaction.as_ref()) => result?,
            }
            for message in mcp.take_diagnostics() {
                tracked_sink(AgentEvent::Warning { message })?;
            }
            let persistence = persistence.as_ref();
            let read_snapshot: &Arc<Mutex<vanora_session::SessionSnapshot>> = read_snapshot;
            let initial_message_entry_ids = active_message_entry_ids(persistence, read_snapshot)?;
            let session_message_entry_ids = Mutex::new(initial_message_entry_ids);
            let mut persist = |message: &model::Message| -> Result<()> {
                let mut entry_ids = session_message_entry_ids
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let entry = append_conversation_message(
                    persistence,
                    read_snapshot,
                    message,
                    &entry_ids,
                )?;
                entry_ids.push(entry.id);
                Ok(())
            };
            let mut persist_retry_exclusion =
                |message_index: usize, reason: &str| -> Result<()> {
                    let entry_id = session_message_entry_ids
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get(message_index)
                        .copied()
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "context exclusion has no session message entry ID for index {message_index}"
                            )
                        })?;
                append_session_entry(
                    persistence,
                    read_snapshot,
                    "context_edit",
                    serde_json::json!({
                        "excludeEntryIds": [entry_id.to_string()],
                        "reason": reason,
                    }),
                )?;
                Ok(())
            };
            let mut persist_goal = |goal: &GoalState| -> Result<()> {
                append_session_entry(
                    persistence,
                    read_snapshot,
                    "goal_state",
                    serde_json::to_value(goal)?,
                )?;
                Ok(())
            };
            let mut persist_todos = |todos: &TodoState| -> Result<()> {
                append_session_entry(
                    persistence,
                    read_snapshot,
                    "todo_state",
                    serde_json::to_value(todos)?,
                )?;
                Ok(())
            };
            let mut persist_plan = |plan: &PlanState| -> Result<()> {
                append_session_entry(
                    persistence,
                    read_snapshot,
                    "plan_state",
                    serde_json::to_value(plan)?,
                )?;
                Ok(())
            };
            let mut persist_codemode_store = |writes: &codemode::StoreWrites| -> Result<()> {
                append_session_entry(
                    persistence,
                    read_snapshot,
                    "codemode_store",
                    serde_json::to_value(writes)?,
                )?;
                Ok(())
            };

            let mut next_prompt = Some(model::UserInput {
                text: prompt,
                images,
            });
            let mut start_turn = 1;
            let mut start_with_follow_up = false;
            loop {
                if pending_switch.has_pending() {
                    apply_pending_switches(
                        provider,
                        subagent_config,
                        request_options,
                        thinking_selection,
                        configured_reasoning,
                        credential_type,
                        runtime_provider_overrides,
                        persistence,
                        read_snapshot,
                        scoped_models,
                        auto_compaction_enabled,
                        auto_retry_enabled,
                        pending_switch,
                        &mut tracked_sink,
                    )
                    .await?;
                }
                let active_system_prompt = plan_system_prompt(
                    &system_prompt,
                    permission.plan.is_active(),
                );
                let outcome = agent::run_prompt_with_queue(
                    provider,
                    messages,
                    tool_dir,
                    tool_workspace,
                    command_executor,
                    permission,
                    *tool_execution_mode,
                    interaction.as_ref(),
                    session_allowed_tools,
                    mcp,
                    Some(self.plugins.as_ref()),
                    &session_id,
                    Some(&plugin_actions),
                    goal,
                    todos,
                    subagent_config,
                    Some(&*background_subagents),
                    &mut self.mid_convo_state,
                    next_prompt.take(),
                    cancellation,
                    &active_system_prompt,
                    None,
                    &mut persist,
                    &mut persist_goal,
                    &mut persist_todos,
                    &mut persist_plan,
                    codemode_store,
                    &mut persist_codemode_store,
                    &queue,
                    request_options,
                    *auto_compaction_enabled,
                    compaction_settings,
                    compaction_active.as_ref(),
                    *auto_retry_enabled,
                    retry_policy,
                    &retry_control,
                    retry_excluded_messages,
                    &mut persist_retry_exclusion,
                    &session_message_entry_ids,
                    start_turn,
                    start_with_follow_up,
                    Some(pending_switch),
                    &mut tracked_sink,
                )
                .await?;
                let cancelled = match outcome {
                    agent::RunPromptOutcome::Completed(cancelled) => cancelled,
                    agent::RunPromptOutcome::PendingSwitch {
                        next_turn,
                        allow_follow_up,
                    } => {
                        start_turn = next_turn;
                        start_with_follow_up = allow_follow_up;
                        continue;
                    }
                };
                start_turn = 1;
                start_with_follow_up = false;
                if cancelled {
                    // Pi emits `agent_end` after an aborted run as well. Keep
                    // that completion marker before releasing idle waiters so
                    // headless consumers can settle the prompt consistently.
                    // A cancelled retry already closed its failed pass.
                    if pass_open.load(Ordering::Relaxed) {
                        tracked_sink(AgentEvent::AgentEnd)?;
                    }
                    persist_completed_rpc_bash_results(
                        bash_control,
                        messages,
                        retry_excluded_messages,
                        persistence,
                        read_snapshot,
                        &mut tracked_sink,
                    )?;
                    return Ok(true);
                }

                if pass_open.load(Ordering::Relaxed) {
                    tracked_sink(AgentEvent::AgentEnd)?;
                }
                persist_completed_rpc_bash_results(
                    bash_control,
                    messages,
                    retry_excluded_messages,
                    persistence,
                    read_snapshot,
                    &mut tracked_sink,
                )?;
                if queue.settle_if_empty() {
                    return Ok(false);
                }

                if !queue.has_pending() && queue.settle_if_empty() {
                    return Ok(false);
                }

                // Input queued by an `agent_end` observer starts one more pass
                // against the same transcript before the session settles.
                tracked_sink(AgentEvent::AgentStart)?;
            }
        }
        .await;

        // Cancellation and errors retain queued input for the next prompt.
        // Deliver the terminal event before publishing idle so waiters cannot
        // observe a settled queue while its final lifecycle event is pending.
        match result {
            Ok(aborted) => {
                self.flush_rpc_bash_results(&mut tracked_sink)?;
                tracked_sink(AgentEvent::AgentSettled { aborted })
            }

            Err(error) => {
                let message = format!("{error:#}");
                let partial_text = if assistant_message_open.load(Ordering::Relaxed) {
                    assistant_text
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone()
                } else {
                    String::new()
                };
                if !sink_failed.load(Ordering::Relaxed)
                    && pass_open.load(Ordering::Relaxed)
                    && !turn_finished.load(Ordering::Relaxed)
                    && let Ok((failure_message, event_value)) = terminal_failure_assistant_message(
                        &self.provider,
                        &message,
                        cancellation.is_cancelled(),
                        &partial_text,
                    )
                {
                    // Only expose the terminal failure in the active context
                    // after its session entry is durable. A failed append must
                    // not leave assistant content the next run can project.
                    let persisted = serde_json::to_value(&failure_message).is_ok_and(|data| {
                        append_session_entry(
                            self.persistence.as_ref(),
                            &self.read_snapshot,
                            "message",
                            data,
                        )
                        .is_ok()
                    });
                    if persisted {
                        self.messages.push(failure_message.clone());
                    }
                    if !assistant_message_open.load(Ordering::Relaxed) {
                        let _ = tracked_sink(AgentEvent::MessageStart {
                            message: event_value.clone(),
                        });
                    }
                    if !sink_failed.load(Ordering::Relaxed) {
                        let _ = tracked_sink(AgentEvent::MessageEnd {
                            message: event_value.clone(),
                        });
                    }
                    if !sink_failed.load(Ordering::Relaxed) {
                        let aborted = cancellation.is_cancelled();
                        let stop_reason = if aborted { "aborted" } else { "error" };
                        let _ = tracked_sink(AgentEvent::TurnEnd {
                            turn: current_turn.load(Ordering::Relaxed),
                            tool_calls: 0,
                            usage: Some(ProviderUsage::default()),
                            stop_reason: Some(stop_reason.to_owned()),
                            response_id: None,
                            error_message: Some(message.clone()),
                            message: Some(event_value),
                            tool_results: Vec::new(),
                        });
                    }
                }
                if !sink_failed.load(Ordering::Relaxed) {
                    let _ = tracked_sink(AgentEvent::AgentError {
                        message: message.clone(),
                    });
                }
                if !sink_failed.load(Ordering::Relaxed) && pass_open.load(Ordering::Relaxed) {
                    let _ = tracked_sink(AgentEvent::AgentEnd);
                }
                let _ = self.flush_rpc_bash_results(&mut tracked_sink);
                if !sink_failed.load(Ordering::Relaxed) {
                    let _ = tracked_sink(AgentEvent::AgentSettled {
                        aborted: cancellation.is_cancelled(),
                    });
                }
                Err(error)
            }
        }
    }

    /// Submit raw image attachments with cancellation support. Image
    /// normalization runs off the async executor and completes before the
    /// session starts persisting the prompt.
    pub async fn prompt_with_raw_images_with_cancel<F>(
        &mut self,
        prompt: String,
        images: Vec<RawImageContent>,
        cancellation: &CancellationToken,
        sink: &mut F,
    ) -> Result<()>
    where
        F: FnMut(AgentEvent) -> Result<()>,
    {
        let Some(prompt) = self.try_plugin_command(prompt).await? else {
            return Ok(());
        };
        let Some(prompt) = self.apply_input_hook(prompt).await? else {
            return Ok(());
        };
        let _run = self
            .queue
            .start(QueueRunState::PreparingPrompt, cancellation.clone())?;
        let prompt = self.queue.expand_prompt(prompt)?;
        let image_resize = self.provider.model_image_resize().cloned();
        let images = normalize_raw_images_for_model(images, image_resize).await?;
        self.queue.start_prepared_prompt();
        self.run_prepared_prompt(prompt, images, cancellation, sink)
            .await
    }

    /// Manually compact the current conversation regardless of the automatic
    /// context threshold. The checkpoint is appended to the active session so
    /// resume and fork replay use the same projection as automatic compaction.
    ///
    /// Like Pi's `AgentSession.compact()`, an active run is aborted first and
    /// allowed to settle before compaction begins. Manual compaction never
    /// retries or continues the interrupted turn. The queue is marked busy for
    /// the complete provider request and checkpoint write, so concurrent RPC
    /// callers can reject another compaction deterministically.
    pub async fn compact(
        &mut self,
        custom_instructions: Option<&str>,
    ) -> Result<ManualCompactionResult> {
        self.compact_with_events(custom_instructions, &mut |_| Ok(()))
            .await
    }

    /// Compact the current conversation and report its lifecycle through the sink.
    pub async fn compact_with_events<F>(
        &mut self,
        custom_instructions: Option<&str>,
        sink: &mut F,
    ) -> Result<ManualCompactionResult>
    where
        F: FnMut(AgentEvent) -> Result<()>,
    {
        if self.queue.snapshot().running {
            // Manual compaction outranks an active prompt. Abort and wait for
            // its lifecycle to settle so the checkpoint sees a stable
            // transcript and the queue guard is free for this compaction.
            self.queue.abort();
            self.queue.wait_for_idle().await;
        }
        let cancellation = CancellationToken::new();
        let _run = self
            .queue
            .start(QueueRunState::Compaction, cancellation.clone())?;
        let compaction_active = Arc::clone(&self.compaction_active);
        let system_prompt = self.system_prompt_with_skills();
        self.refresh_request_session_id();

        sink(AgentEvent::CompactionStart {
            reason: CompactionReason::Manual,
        })?;

        let result = async {
            tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                let _ = self.mcp.take_diagnostics();
                anyhow::bail!("Compaction cancelled");
            }
            result = self
                .mcp
                .connect(self.permission_mode, self.interaction.as_ref()) => result?,
            }
            let _ = self.mcp.take_diagnostics();
            let persistence = self.persistence.as_ref();
            let read_snapshot = &self.read_snapshot;
            let message_entry_ids = active_message_entry_ids(persistence, read_snapshot)?;
            let mut persist = |message: &model::Message| -> Result<()> {
                append_conversation_message(
                    persistence,
                    read_snapshot,
                    message,
                    &message_entry_ids,
                )?;
                Ok(())
            };
            agent::compact_manually(
                &self.provider,
                &mut self.messages,
                &self.mcp,
                &system_prompt,
                &cancellation,
                &self.request_options,
                self.auto_retry_enabled,
                self.retry_policy,
                self.compaction_settings,
                compaction_active.as_ref(),
                &self.retry_excluded_messages,
                custom_instructions,
                &message_entry_ids,
                &mut persist,
            )
            .await
        }
        .await;

        match &result {
            Ok(compaction) => sink(AgentEvent::CompactionEnd {
                reason: CompactionReason::Manual,
                result: Some(compaction.clone()),
                aborted: false,
                will_retry: false,
                error_message: None,
            })?,
            Err(error) => {
                let aborted = cancellation.is_cancelled();
                sink(AgentEvent::CompactionEnd {
                    reason: CompactionReason::Manual,
                    result: None,
                    aborted,
                    will_retry: false,
                    error_message: (!aborted).then(|| format!("Compaction failed: {error:#}")),
                })?;
            }
        }
        result
    }

    /// Number of normalized records retained in this in-memory conversation.
    pub fn message_count(&self) -> usize {
        self.messages.len()
    }
}

/// Runs one prompt through the shared headless conversation runtime.
pub async fn run<F>(config: RunConfig, prompt: String, sink: &mut F) -> Result<()>
where
    F: FnMut(AgentEvent) -> Result<()>,
{
    AgentSession::new(config)?.prompt(prompt, sink).await
}

#[cfg(test)]
mod session_tree_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nested_tree_preserves_order_and_checks_the_encoded_depth() {
        let entries = [
            json!({"id": "root", "parent_id": null}),
            json!({"id": "later", "parent_id": "root", "created_at_ms": 5}),
            json!({"id": "earlier", "parent_id": "root", "created_at_ms": 2}),
            json!({"id": "another-root", "parent_id": null}),
        ];
        let encode_id = |entry: &Value| entry["id"].clone();
        let timestamp =
            build_session_tree(&entries, SessionTreeOrder::Timestamp, 5, encode_id).unwrap();
        assert_eq!(timestamp[0]["children"][0]["entry"], "earlier");
        assert_eq!(timestamp[0]["children"][1]["entry"], "later");
        assert_eq!(timestamp[1]["entry"], "another-root");

        let appended =
            build_session_tree(&entries, SessionTreeOrder::Append, 5, encode_id).unwrap();
        assert_eq!(appended[0]["children"][0]["entry"], "later");

        let too_deep = build_session_tree(
            &entries,
            SessionTreeOrder::Append,
            5,
            |entry| json!({"nested": {"id": entry["id"]}}),
        );
        assert!(too_deep.unwrap_err().to_string().contains("get_entries"));
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn queued_plugin_command_executes_at_turn_boundary() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("index.js"),
            r#"
module.exports = function (vanora) {
  vanora.registerCommand("greet", {
    description: "Greet",
    handler(args) { return { prompt: "Handled " + args }; }
  });
};
"#,
        )
        .unwrap();
        let manifest: plugins::PluginManifest = serde_json::from_value(serde_json::json!({
            "apiVersion": 1,
            "name": "queue-plugin",
            "version": "0.1.0",
            "runtime": { "kind": "inprocess-quickjs", "entry": "index.js" }
        }))
        .unwrap();
        let mut manager = plugins::PluginManager::empty();
        manager
            .load_plugin(manifest, directory.path().to_path_buf())
            .await
            .unwrap();
        let plugins = Arc::new(manager);

        let queue = AgentQueueHandle::new(SessionDefaults::default());
        queue.set_plugins(Arc::clone(&plugins));
        let cancellation = CancellationToken::new();
        let _run = queue
            .start(QueueRunState::Prompt, cancellation.clone())
            .unwrap();
        queue.set_plugin_context(
            plugins,
            directory.path().to_path_buf(),
            "s1".to_owned(),
            None,
        );
        queue
            .prompt("/greet Ada", Some(PromptBehavior::Steer))
            .unwrap();
        let ready = queue
            .take_inputs_for_turn(true, None, &cancellation)
            .await
            .unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].text, "Handled Ada");
    }

    #[test]
    fn closing_an_empty_run_keeps_it_active_through_settlement() {
        let queue = AgentQueueHandle::new(SessionDefaults::default());
        let run = queue
            .start(QueueRunState::Prompt, CancellationToken::new())
            .unwrap();
        assert!(queue.settle_if_empty());
        assert!(queue.snapshot().running);
        assert!(queue.snapshot().streaming);
        assert!(
            queue
                .prompt("Too late", Some(PromptBehavior::FollowUp))
                .is_err()
        );

        drop(run);
        assert!(!queue.snapshot().running);
        assert!(!queue.snapshot().streaming);
    }

    #[test]
    fn attachment_preparation_obeys_clear_and_abort() {
        tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let (started, blocking_started) = tokio::sync::oneshot::channel();
                let (release, blocked) = tokio::sync::oneshot::channel();
                let blocker = tokio::task::spawn_blocking(move || {
                    let _ = started.send(());
                    let _ = blocked.blocking_recv();
                });
                blocking_started.await.unwrap();

                let queue = AgentQueueHandle::new(SessionDefaults::default());
                let cancellation = CancellationToken::new();
                let _run = queue
                    .start(QueueRunState::Prompt, cancellation.clone())
                    .unwrap();
                let image = RawImageContent::from_image_bytes(b"\xff\xd8\xff\xe0").unwrap();

                queue
                    .follow_up_with_raw_images("Clear this", vec![image.clone()])
                    .await
                    .unwrap();
                let prepare = queue.take_inputs_for_turn(true, None, &cancellation);
                tokio::pin!(prepare);
                assert!(futures_util::poll!(prepare.as_mut()).is_pending());
                assert_eq!(queue.clear_queue().follow_up, ["Clear this"]);
                queue.follow_up("Replacement");
                let ready = tokio::time::timeout(Duration::from_secs(2), prepare)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(ready.len(), 1);
                assert_eq!(ready[0].text, "Replacement");
                assert!(queue.snapshot().follow_up.is_empty());

                queue
                    .follow_up_with_raw_images("Keep this", vec![image])
                    .await
                    .unwrap();
                let prepare = queue.take_inputs_for_turn(true, None, &cancellation);
                tokio::pin!(prepare);
                assert!(futures_util::poll!(prepare.as_mut()).is_pending());
                cancellation.cancel();
                let ready = tokio::time::timeout(Duration::from_secs(2), prepare)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(ready.is_empty());
                assert_eq!(queue.snapshot().follow_up, ["Keep this"]);

                release.send(()).unwrap();
                blocker.await.unwrap();
            });
    }
}

#[cfg(test)]
mod plugin_notification_tests {
    use super::*;

    #[test]
    fn maps_message_and_tool_execution_events() {
        let (name, payload) = plugin_notification(&AgentEvent::MessageStart {
            message: serde_json::json!({"role": "assistant"}),
        })
        .unwrap();
        assert_eq!(name, plugins::PluginEventName::MessageStart);
        assert_eq!(payload["message"]["role"], "assistant");

        let (name, payload) = plugin_notification(&AgentEvent::TextDelta {
            text: "hi".to_owned(),
        })
        .unwrap();
        assert_eq!(name, plugins::PluginEventName::MessageUpdate);
        assert_eq!(payload["delta"], "hi");

        let (name, payload) = plugin_notification(&AgentEvent::MessageEnd {
            message: serde_json::json!({"role": "assistant", "content": "done"}),
        })
        .unwrap();
        assert_eq!(name, plugins::PluginEventName::MessageEnd);
        assert_eq!(payload["message"]["content"], "done");

        let (name, payload) = plugin_notification(&AgentEvent::ToolCallStart {
            id: "call-1".to_owned(),
            name: "read".to_owned(),
            input: serde_json::json!({"path": "a"}),
            arguments_error: None,
        })
        .unwrap();
        assert_eq!(name, plugins::PluginEventName::ToolExecutionStart);
        assert_eq!(payload["toolCallId"], "call-1");
        assert_eq!(payload["toolName"], "read");

        let (name, payload) = plugin_notification(&AgentEvent::ToolCallOutput {
            id: "call-1".to_owned(),
            delta: "out".to_owned(),
            truncated: false,
        })
        .unwrap();
        assert_eq!(name, plugins::PluginEventName::ToolExecutionUpdate);
        assert_eq!(payload["delta"], "out");

        let (name, payload) = plugin_notification(&AgentEvent::ToolCallEnd {
            id: "call-1".to_owned(),
            name: "read".to_owned(),
            content: "done".to_owned(),
            is_error: false,
            details: None,
            duration_ms: Some(3),
        })
        .unwrap();
        assert_eq!(name, plugins::PluginEventName::ToolExecutionEnd);
        assert_eq!(payload["content"], "done");
        assert_eq!(payload["durationMs"], 3);
    }
}

#[cfg(test)]
mod session_initialization_tests {
    use super::*;
    use serde_json::json;
    use vanora_session::SessionEntry;

    fn run_config(directory: &Path) -> RunConfig {
        RunConfig {
            provider: "openai".parse().unwrap(),
            api: Some(ProviderApi::OpenAiResponses),
            model: "gpt-4o-mini".into(),
            api_key: "test-key".into(),
            api_key_override: None,
            base_url_override: None,
            base_url: None,
            google_cloud_project: None,
            google_cloud_location: None,
            tool_dir: directory.to_path_buf(),
            no_context_files: true,
            system_prompt: None,
            append_system_prompt: Vec::new(),
            agent_user_dir: directory.join("user-agents"),
            agent_project_dir: directory.join("project-agents"),
            request_options: Default::default(),
            thinking_selection: ThinkingSelection::Unspecified,
            permission_mode: Default::default(),
            permission_preset: None,
            tool_execution_mode: Default::default(),
            mcp: Default::default(),
            scoped_models: Vec::new(),
        }
    }

    async fn apply_pending(session: &mut AgentSession, pending: &PendingSwitchHandle) {
        apply_pending_switches(
            &mut session.provider,
            &mut session.subagent_config,
            &mut session.request_options,
            &mut session.thinking_selection,
            &mut session.configured_reasoning,
            &mut session.credential_type,
            &session.runtime_provider_overrides,
            session.persistence.as_ref(),
            &session.read_snapshot,
            &session.scoped_models,
            &mut session.auto_compaction_enabled,
            &mut session.auto_retry_enabled,
            pending,
            &mut |_| Ok(()),
        )
        .await
        .unwrap();
    }

    fn last_entry(snapshot: &vanora_session::SessionSnapshot, kind: &str) -> Value {
        snapshot
            .active_branch()
            .unwrap()
            .into_iter()
            .rev()
            .find(|entry| entry.kind == kind)
            .unwrap_or_else(|| panic!("missing {kind} entry"))
            .data
            .clone()
    }

    #[tokio::test]
    async fn plugin_commands_are_listed_and_executed() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("index.js"),
            r#"
module.exports = function (vanora) {
  vanora.registerCommand("hello", {
    description: "Say hello",
    argumentHint: "<name>",
    handler(args) { return { prompt: "Handled " + args }; }
  });
};
"#,
        )
        .unwrap();
        let manifest: plugins::PluginManifest = serde_json::from_value(json!({
            "apiVersion": 1,
            "name": "cli-plugin",
            "version": "0.1.0",
            "runtime": { "kind": "inprocess-quickjs", "entry": "index.js" }
        }))
        .unwrap();
        let mut manager = plugins::PluginManager::empty();
        manager
            .load_plugin(manifest, directory.path().to_path_buf())
            .await
            .unwrap();

        let mut session = AgentSession::new(run_config(directory.path())).unwrap();
        session.set_plugins(Arc::new(manager));

        let metadata = session.queue.prompt_command_metadata(false);
        let commands = metadata["commands"].as_array().unwrap();
        assert!(commands.iter().any(|command| {
            command["name"] == "hello"
                && command["source"] == "plugin"
                && command["argumentHint"] == "<name>"
        }));

        let prompt = session
            .try_plugin_command("/hello Ada".to_owned())
            .await
            .unwrap();
        assert_eq!(prompt.as_deref(), Some("Handled Ada"));

        let unknown = session
            .try_plugin_command("/missing Ada".to_owned())
            .await
            .unwrap();
        assert_eq!(unknown.as_deref(), Some("/missing Ada"));
    }

    #[tokio::test]
    async fn plugin_actions_read_session_settings() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = AgentSession::new(run_config(directory.path())).unwrap();
        session.set_settings(Arc::new(VanoraSettings {
            default_model: Some("model-x".to_owned()),
            ..VanoraSettings::default()
        }));
        let actions = session.plugin_actions(&CancellationToken::new());
        let value = actions
            .call(
                "settings.get",
                json!({"key": "defaultModel"}),
                &plugins::PluginPermissions::default(),
            )
            .await
            .unwrap();
        assert_eq!(value, json!("model-x"));
    }

    #[test]
    fn frontend_goal_actions_persist_and_accept_codex_objective_keys() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = AgentSession::new(run_config(directory.path())).unwrap();
        assert!(session.goal_state().current().is_none());

        let result = session
            .apply_goal_action(&json!({
                "action": "set",
                "objective": "Align /goal with Codex"
            }))
            .unwrap();
        assert!(result.message.contains("Align /goal with Codex"));
        assert_eq!(
            session.goal_state().current().unwrap().title,
            "Align /goal with Codex"
        );
        let snapshot = session.session_read_handle().unwrap().load().unwrap();
        assert_eq!(snapshot.goal["goal"]["title"], "Align /goal with Codex");

        // Codex refuses a second goal while the first one is unfinished.
        let error = session
            .apply_goal_action(&json!({"action": "set", "objective": "Replace it"}))
            .unwrap_err();
        assert!(error.to_string().contains("unfinished goal"), "{error:#}");
        assert_eq!(
            session.goal_state().current().unwrap().title,
            "Align /goal with Codex"
        );

        // `edit` keeps the goal identity and replaces only the objective.
        let first_id = session.goal_state().current().unwrap().id;
        let edited = session
            .apply_goal_action(&json!({"action": "edit", "objective": "Align /goal exactly"}))
            .unwrap();
        assert!(edited.message.contains("objective updated"), "{edited:?}");
        assert_eq!(session.goal_state().current().unwrap().id, first_id);
        assert_eq!(
            session.goal_state().current().unwrap().title,
            "Align /goal exactly"
        );

        let error = session
            .apply_goal_action(&json!({"action": "edit", "objective": "  "}))
            .unwrap_err();
        assert!(error.to_string().contains("must not be empty"), "{error:#}");

        // Editing a paused goal keeps it paused.
        session
            .apply_goal_action(&json!({"action": "pause"}))
            .unwrap();
        assert_eq!(
            session.goal_state().current().unwrap().status,
            GoalStatus::Paused
        );
        session
            .apply_goal_action(&json!({"action": "edit", "objective": "Paused objective"}))
            .unwrap();
        assert_eq!(
            session.goal_state().current().unwrap().status,
            GoalStatus::Paused
        );
        session
            .apply_goal_action(&json!({"action": "resume"}))
            .unwrap();
        assert_eq!(
            session.goal_state().current().unwrap().status,
            GoalStatus::Active
        );

        // A completed goal can be replaced by a new one.
        session
            .apply_goal_action(&json!({"action": "complete", "evidence": "checked"}))
            .unwrap();
        let replacement = session
            .apply_goal_action(&json!({"action": "set", "objective": "Next objective"}))
            .unwrap();
        assert!(replacement.message.contains("Next objective"));
        assert_ne!(session.goal_state().current().unwrap().id, first_id);

        session
            .apply_goal_action(&json!({"action": "clear"}))
            .unwrap();
        assert!(session.goal_state().current().is_none());
        let error = session
            .apply_goal_action(&json!({"action": "edit", "objective": "Nothing to edit"}))
            .unwrap_err();
        assert!(error.to_string().contains("no current goal"), "{error:#}");

        let error = session
            .apply_goal_action(&json!({"action": "set", "objective": ""}))
            .unwrap_err();
        assert!(error.to_string().contains("title"), "{error:#}");

        let snapshot = session.session_read_handle().unwrap().load().unwrap();
        assert_eq!(snapshot.goal["goal"], Value::Null);
    }

    fn assert_runtime_settings(session: &AgentSession, expected: SessionDefaults) {
        let queue = session.queue_handle().snapshot();
        assert_eq!(queue.steering_mode, expected.steering_mode);
        assert_eq!(queue.follow_up_mode, expected.follow_up_mode);
        assert_eq!(
            session.auto_compaction_enabled(),
            expected.auto_compaction_enabled
        );
        assert_eq!(session.auto_retry_enabled(), expected.auto_retry_enabled);
        assert_eq!(
            session.retry_policy,
            agent::RetryPolicy {
                max_retries: expected.retry_max_retries,
                base_delay_ms: expected.retry_base_delay_ms,
                max_agent_delay_ms: expected.retry_max_agent_delay_ms,
            }
        );
        assert_eq!(
            session.compaction_settings,
            agent::CompactionSettings {
                reserve_tokens: expected.compaction_reserve_tokens,
                keep_recent_tokens: expected.compaction_keep_recent_tokens,
            }
        );
        let snapshot = session.session_read_handle().unwrap().load_flat().unwrap();
        assert_eq!(
            snapshot.auto_compaction_enabled,
            expected.auto_compaction_enabled
        );
        assert_eq!(snapshot.auto_retry_enabled, expected.auto_retry_enabled);
    }

    #[test]
    fn plan_actions_persist_and_resume_with_the_previous_policy() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.permission_preset = Some(PermissionPreset::Plan);
        let mut session =
            AgentSession::create_with_id(config.clone(), store.clone(), SessionId::new()).unwrap();
        assert!(session.plan_state().is_active());
        assert_eq!(session.permission_policy().sandbox, SandboxMode::ReadOnly);

        session
            .apply_plan_action(&json!({"action": "off"}))
            .unwrap();
        assert!(!session.plan_state().is_active());
        assert_eq!(
            session.permission_policy(),
            PermissionPreset::Default.policy()
        );
        session.apply_plan_action(&json!({"action": "on"})).unwrap();
        session
            .apply_plan_action(&json!({"action": "set", "plan": "1. Add the gate"}))
            .unwrap();
        assert_eq!(session.plan_state().plan(), Some("1. Add the gate"));
        let id = session.session_id().unwrap();
        drop(session);

        let resumed = AgentSession::resume(config, store.clone(), id).unwrap();
        assert!(resumed.plan_state().is_active());
        assert_eq!(resumed.plan_state().plan(), Some("1. Add the gate"));
        assert_eq!(resumed.permission_policy().sandbox, SandboxMode::ReadOnly);

        // A persisted inactive plan must not keep a Plan preset session in
        // read-only mode forever.
        let mut inactive_config = run_config(directory.path());
        inactive_config.permission_preset = Some(PermissionPreset::Plan);
        let mut inactive =
            AgentSession::create_with_id(inactive_config.clone(), store.clone(), SessionId::new())
                .unwrap();
        inactive
            .apply_plan_action(&json!({"action": "off"}))
            .unwrap();
        let inactive_id = inactive.session_id().unwrap();
        drop(inactive);
        let resumed_inactive = AgentSession::resume(inactive_config, store, inactive_id).unwrap();
        assert!(!resumed_inactive.plan_state().is_active());
        assert_eq!(
            resumed_inactive.permission_policy(),
            PermissionPreset::Default.policy()
        );
    }

    #[tokio::test]
    async fn direct_rpc_bash_is_denied_in_plan_mode() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = run_config(directory.path());
        config.permission_preset = Some(PermissionPreset::Plan);
        let mut session = AgentSession::new(config).unwrap();
        session.apply_plan_action(&json!({"action": "on"})).unwrap();
        let handle = session.rpc_bash_execution_handle();
        let task = handle.start("true", false);
        let error = task
            .execute_and_record(&mut |_delta| Ok(()))
            .await
            .expect_err("plan mode must not run direct RPC bash");
        assert!(
            error.to_string().contains("not permitted"),
            "unexpected error: {error:#}"
        );
    }

    #[test]
    fn in_memory_sessions_keep_a_stable_provider_routing_id() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = AgentSession::new(run_config(directory.path())).unwrap();

        session.refresh_request_session_id();
        let first = session
            .request_options
            .session_id
            .clone()
            .expect("in-memory routing ID");
        assert!(!first.is_empty());
        session.refresh_request_session_id();
        assert_eq!(
            session.request_options.session_id.as_deref(),
            Some(first.as_str())
        );
        assert_eq!(
            session
                .subagent_config
                .request_options
                .session_id
                .as_deref(),
            Some(first.as_str())
        );
    }

    #[test]
    fn scoped_models_are_retained_on_the_session() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = run_config(directory.path());
        config.scoped_models = vec![
            ScopedModel {
                provider: "anthropic".to_owned(),
                model_id: "claude-sonnet-4-5".to_owned(),
                thinking_level: Some(ThinkingSelection::Level(ThinkingLevel::High)),
            },
            ScopedModel {
                provider: "openai".to_owned(),
                model_id: "gpt-6.1-sol".to_owned(),
                thinking_level: None,
            },
        ];

        let expected = config.scoped_models.clone();
        let mut session = AgentSession::new(config).unwrap();
        assert_eq!(session.scoped_models(), expected.as_slice());

        let replacement = vec![ScopedModel {
            provider: "google".to_owned(),
            model_id: "gemini-3-pro".to_owned(),
            thinking_level: None,
        }];
        session.set_scoped_models(replacement.clone());
        assert_eq!(session.scoped_models(), replacement.as_slice());
    }

    #[test]
    fn legacy_runtime_defaults_use_pis_retry_and_compaction_values() {
        let defaults: SessionDefaults = serde_json::from_value(json!({
            "steeringMode": "one-at-a-time",
            "followUpMode": "one-at-a-time",
            "autoCompactionEnabled": false,
            "autoRetryEnabled": false
        }))
        .unwrap();

        assert_eq!(defaults.retry_max_retries, 3);
        assert_eq!(defaults.retry_base_delay_ms, 2_000);
        assert_eq!(defaults.retry_max_agent_delay_ms, 60_000);
        assert_eq!(defaults.compaction_reserve_tokens, 16_384);
        assert_eq!(defaults.compaction_keep_recent_tokens, 20_000);
    }

    #[test]
    fn fresh_memory_sessions_report_defaults_before_input() {
        let directory = tempfile::tempdir().unwrap();
        let defaults = SessionDefaults {
            steering_mode: QueueMode::All,
            follow_up_mode: QueueMode::OneAtATime,
            auto_compaction_enabled: false,
            auto_retry_enabled: false,
            codemode_mode: CodeModeMode::On,
            codemode_inline_budget: None,
            retry_max_retries: 7,
            retry_base_delay_ms: 250,
            retry_max_agent_delay_ms: 3_000,
            compaction_reserve_tokens: 1_234,
            compaction_keep_recent_tokens: 5_678,
        };
        let config = run_config(directory.path()).with_session_defaults(defaults);
        let mut session = AgentSession::new(config).unwrap();
        assert_runtime_settings(&session, defaults);

        session.queue_handle().set_follow_up_mode(QueueMode::All);
        session.set_auto_retry_enabled(true).unwrap();
        assert_eq!(session.new_session(None).unwrap(), None);
        assert_runtime_settings(
            &session,
            SessionDefaults {
                follow_up_mode: QueueMode::All,
                auto_retry_enabled: true,
                ..defaults
            },
        );
        assert!(
            session
                .session_read_handle()
                .unwrap()
                .load_flat()
                .unwrap()
                .entries
                .is_empty()
        );
    }

    #[tokio::test]
    async fn manual_compaction_aborts_and_waits_for_an_active_run() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = AgentSession::new(run_config(directory.path())).unwrap();
        let queue = session.queue_handle();
        let run = queue
            .start(QueueRunState::Prompt, CancellationToken::new())
            .unwrap();
        let release = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            drop(run);
        });

        let mut events = Vec::new();
        let result = session
            .compact_with_events(None, &mut |event| {
                events.push(matches!(event, AgentEvent::CompactionStart { .. }));
                Ok(())
            })
            .await;

        let error = result.expect_err("empty session has nothing to compact");
        assert!(
            error.to_string().contains("Nothing to compact"),
            "{error:#}"
        );
        assert!(
            !error.to_string().contains("already processing"),
            "{error:#}"
        );
        assert_eq!(events, [true, false]);
        release.await.unwrap();
        assert!(!queue.status().running);
    }

    #[tokio::test]
    async fn reserved_session_defaults_restore_including_at_earlier_fork_points() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let config = run_config(directory.path());
        let defaults = SessionDefaults {
            steering_mode: QueueMode::OneAtATime,
            follow_up_mode: QueueMode::All,
            auto_compaction_enabled: false,
            auto_retry_enabled: false,
            codemode_mode: CodeModeMode::On,
            codemode_inline_budget: None,
            retry_max_retries: 9,
            retry_base_delay_ms: 300,
            retry_max_agent_delay_ms: 2_500,
            compaction_reserve_tokens: 2_222,
            compaction_keep_recent_tokens: 4_444,
        };
        let id = SessionId::new();
        let mut session = AgentSession::create_with_id(
            config.clone().with_session_defaults(defaults),
            store.clone(),
            id,
        )
        .unwrap();
        assert_runtime_settings(&session, defaults);
        let source = store.load(id).unwrap();
        assert_eq!(source.metadata.0["runtimeDefaults"], json!(defaults));
        assert!(source.entries.is_empty());

        let first = store
            .append(
                id,
                "message",
                json!({"type": "user", "payload": "Fork here"}),
            )
            .unwrap();
        session.set_auto_retry_enabled(true).unwrap();
        session.queue_handle().set_steering_mode(QueueMode::All);
        drop(session);

        let mut resumed = AgentSession::resume(config.clone(), store.clone(), id).unwrap();
        assert_runtime_settings(
            &resumed,
            SessionDefaults {
                auto_retry_enabled: true,
                ..defaults
            },
        );
        resumed.queue_handle().set_steering_mode(QueueMode::All);
        let fork = resumed
            .fork_session(Some(first.id), SessionForkPosition::At)
            .await
            .unwrap();
        assert_runtime_settings(&resumed, defaults);
        assert_eq!(
            store.load(fork.session_id).unwrap().metadata.0["runtimeDefaults"],
            json!(defaults)
        );

        resumed.queue_handle().set_steering_mode(QueueMode::All);
        let next_id = resumed
            .new_session(Some(&fork.session_id.to_string()))
            .unwrap()
            .unwrap();
        let next = AgentSession::resume(config, store, next_id).unwrap();
        assert_runtime_settings(
            &next,
            SessionDefaults {
                steering_mode: QueueMode::All,
                ..defaults
            },
        );
    }

    #[test]
    fn older_sessions_use_the_built_in_defaults_and_recorded_toggles() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let config = run_config(directory.path());
        let older = store.create(SessionMetadata::empty()).unwrap();
        let session = AgentSession::resume(config.clone(), store.clone(), older.id).unwrap();
        assert_runtime_settings(&session, SessionDefaults::default());

        store
            .append(
                older.id,
                "agent_settings_change",
                json!({"autoCompactionEnabled": true, "autoRetryEnabled": false}),
            )
            .unwrap();
        let resumed = AgentSession::resume(config, store, older.id).unwrap();
        assert_runtime_settings(
            &resumed,
            SessionDefaults {
                auto_retry_enabled: false,
                ..SessionDefaults::default()
            },
        );
    }

    #[test]
    fn resume_ignores_unknown_entry_kinds_but_keeps_messages_and_settings() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let config = run_config(directory.path());
        let session = AgentSession::create(config.clone(), store.clone()).unwrap();
        let id = session.session_id().unwrap();
        store
            .append(id, "message", json!({"type": "user", "payload": "hello"}))
            .unwrap();
        store
            .append(
                id,
                "agent_settings_change",
                json!({"autoCompactionEnabled": false, "autoRetryEnabled": false}),
            )
            .unwrap();
        store
            .append(id, "future_entry_kind", json!({"version": 2}))
            .unwrap();
        drop(session);

        let resumed = AgentSession::resume(config, store, id).unwrap();
        assert_eq!(resumed.messages.len(), 1);
        assert!(!resumed.auto_compaction_enabled);
        assert!(!resumed.auto_retry_enabled);
        let projected = resumed
            .session_read_handle()
            .expect("persisted session exposes a read handle")
            .load_flat()
            .unwrap();
        assert_eq!(projected.message_count, 1);
        assert_eq!(projected.messages.len(), 1);
        assert!(!projected.auto_compaction_enabled);
        assert!(!projected.auto_retry_enabled);
    }

    #[tokio::test]
    async fn resume_uses_the_recorded_working_directory_unless_overridden() {
        let parent = tempfile::tempdir().unwrap();
        let project = parent.path().join("project-a");
        let elsewhere = parent.path().join("project-b");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let project = project.canonicalize().unwrap();
        let elsewhere = elsewhere.canonicalize().unwrap();
        let store = SessionStore::project(&project);
        let created = AgentSession::create(run_config(&project), store.clone()).unwrap();
        let id = created.session_id().unwrap();
        assert_eq!(vanora_core_session_cwd(&store, id), Some(project.clone()));
        drop(created);

        let mut resumed = AgentSession::resume(run_config(&elsewhere), store.clone(), id).unwrap();
        assert_eq!(resumed.tool_dir, project);
        let mut output = String::new();
        let result = resumed
            .execute_bash_rpc(
                "pwd",
                true,
                &mut |delta| {
                    output.push_str(delta);
                    Ok(())
                },
                &mut |_| Ok(()),
            )
            .await
            .unwrap();
        assert_eq!(
            result.output.trim(),
            project.to_string_lossy(),
            "bash must start in the session working directory"
        );
        assert_eq!(output.trim(), project.to_string_lossy());

        let explicit =
            AgentSession::resume_with_tool_dir(run_config(&elsewhere), store, id).unwrap();
        assert_eq!(explicit.tool_dir, elsewhere);
    }

    fn vanora_core_session_cwd(store: &SessionStore, id: SessionId) -> Option<PathBuf> {
        store
            .load(id)
            .ok()
            .and_then(|snapshot| session_working_directory(&snapshot))
    }

    #[tokio::test]
    async fn reserved_create_and_fork_save_thinking_before_resume() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.model = "gpt-5.4".to_owned();
        config.thinking_selection = ThinkingSelection::Level(ThinkingLevel::Low);

        let id = SessionId::new();
        let session = AgentSession::create_with_id(config.clone(), store.clone(), id).unwrap();
        assert_eq!(session.session_id(), Some(id));
        let source = store.load(id).unwrap();
        let [initial] = source.entries.as_slice() else {
            panic!("expected one initial thinking selection");
        };
        assert_eq!(source.active_leaf, Some(initial.id));
        assert_eq!(initial.kind, "thinking_level_change");
        assert_eq!(initial.data, json!({"thinkingLevel": "low"}));

        let (_, extra_entry) = prepare_session_fork(&config, &source, source.active_leaf)
            .await
            .unwrap();
        assert!(extra_entry.is_none());

        config.thinking_selection = ThinkingSelection::Off;
        let (fork_config, extra_entry) = prepare_session_fork(&config, &source, source.active_leaf)
            .await
            .unwrap();
        let target = SessionId::new();
        let fork = store
            .create_branch_with_id(id, source.active_leaf, target, extra_entry)
            .unwrap();
        let [copied, changed] = fork.entries.as_slice() else {
            panic!("expected the copied selection and override");
        };
        assert_eq!(fork.active_leaf, Some(changed.id));
        assert_eq!(changed.parent_id, Some(copied.id));
        assert_eq!(changed.kind, "thinking_level_change");
        assert_eq!(changed.data, json!({"thinkingLevel": "off"}));

        let resumed = AgentSession::resume(fork_config, store.clone(), target).unwrap();
        assert_eq!(resumed.thinking_selection(), ThinkingSelection::Off);
        assert_eq!(store.load(target).unwrap(), fork);
        assert_eq!(store.load(id).unwrap(), source);
    }

    #[test]
    fn persistent_session_stats_read_the_store_snapshot() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let config = run_config(directory.path());
        let session = AgentSession::create(config.clone(), store.clone()).unwrap();
        let id = session.session_id().unwrap();
        assert_eq!(session.session_stats().total_messages, 0);

        store
            .append(
                id,
                "message",
                json!({"type": "user", "payload": "stored prompt"}),
            )
            .unwrap();
        let stats = session.session_stats();
        assert_eq!(stats.user_messages, 1);
        assert_eq!(stats.total_messages, 1);

        let resumed = AgentSession::resume(config, store, id).unwrap();
        let resumed_stats = resumed.session_stats();
        assert_eq!(resumed_stats.user_messages, 1);
        assert_eq!(resumed_stats.total_messages, 1);
    }

    #[test]
    fn compaction_checkpoints_and_rpc_bash_are_classified_separately() {
        let checkpoint_response_id = json!({
            "version": 1,
            "summary": "Earlier work",
            "tokensBefore": 50_000,
            "retainedMessages": 0,
            "usage": {"input_tokens": 100, "output_tokens": 20}
        })
        .to_string();
        let entries = vec![
            SessionEntry {
                id: EntryId::new(),
                parent_id: None,
                created_at_ms: 0,
                kind: "message".to_owned(),
                data: json!({
                    "type": "user_at",
                    "payload": {"text": "hello", "timestamp": 1}
                }),
            },
            SessionEntry {
                id: EntryId::new(),
                parent_id: None,
                created_at_ms: 0,
                kind: "message".to_owned(),
                data: json!({
                    "type": "assistant",
                    "payload": {
                        "text": "response",
                        "tool_calls": [],
                        "usage": {"input_tokens": 10, "output_tokens": 5}
                    }
                }),
            },
            SessionEntry {
                id: EntryId::new(),
                parent_id: None,
                created_at_ms: 0,
                kind: "message".to_owned(),
                data: json!({
                    "type": "tool_result",
                    "payload": {
                        "id": "call",
                        "content": "result",
                        "is_error": false,
                        "replay": {"usage": {"cacheRead": 3}}
                    }
                }),
            },
            SessionEntry {
                id: EntryId::new(),
                parent_id: None,
                created_at_ms: 0,
                kind: "message".to_owned(),
                data: json!({
                    "type": "assistant",
                    "payload": {
                        "text": "",
                        "tool_calls": [],
                        "stop_reason": crate::model::COMPACTION_CHECKPOINT_STOP_REASON,
                        "response_id": checkpoint_response_id
                    }
                }),
            },
            SessionEntry {
                id: EntryId::new(),
                parent_id: None,
                created_at_ms: 0,
                kind: "message".to_owned(),
                data: json!({
                    "type": "user",
                    "payload": "Ran `pwd`\n```\n/tmp\n```",
                    "vanoraRpcBash": true
                }),
            },
        ];
        let snapshot = SessionSnapshot {
            id: SessionId::new(),
            created_at_ms: 0,
            metadata: SessionMetadata::empty(),
            entries,
            active_leaf: None,
        };

        let stats = compute_session_stats(&snapshot, None);

        assert_eq!(stats.user_messages, 1);
        assert_eq!(stats.assistant_messages, 1);
        assert_eq!(stats.tool_results, 1);
        assert_eq!(stats.total_messages, 4);
        assert_eq!(stats.tokens.input, 110);
        assert_eq!(stats.tokens.output, 25);
        assert_eq!(stats.tokens.cache_read, 3);
        assert_eq!(stats.tokens.total, 138);
    }

    #[test]
    fn compaction_entry_usage_is_counted_once() {
        let entries = vec![
            SessionEntry {
                id: EntryId::new(),
                parent_id: None,
                created_at_ms: 0,
                kind: "message".to_owned(),
                data: json!({
                    "type": "user_at",
                    "payload": {"text": "hello", "timestamp": 1}
                }),
            },
            SessionEntry {
                id: EntryId::new(),
                parent_id: None,
                created_at_ms: 0,
                kind: COMPACTION_ENTRY_KIND.to_owned(),
                data: json!({
                    "summary": "Earlier work",
                    "tokensBefore": 50_000,
                    "details": {
                        "kind": crate::model::COMPACTION_CHECKPOINT_STOP_REASON,
                        "checkpoint": {
                            "version": 1,
                            "summary": "Earlier work",
                            "tokensBefore": 50_000,
                            "retainedMessages": 0,
                            "usage": {"input_tokens": 999, "output_tokens": 999}
                        }
                    },
                    "fromHook": false,
                    "usage": {"input_tokens": 100, "output_tokens": 20}
                }),
            },
        ];
        let snapshot = SessionSnapshot {
            id: SessionId::new(),
            created_at_ms: 0,
            metadata: SessionMetadata::empty(),
            entries,
            active_leaf: None,
        };

        let stats = compute_session_stats(&snapshot, None);

        assert_eq!(stats.total_messages, 1);
        assert_eq!(stats.tokens.input, 100);
        assert_eq!(stats.tokens.output, 20);
        assert_eq!(stats.tokens.total, 120);
    }

    #[test]
    fn user_at_entries_are_fork_messages() {
        let id = EntryId::new();
        let entries = [SessionEntry {
            id,
            parent_id: None,
            created_at_ms: 0,
            kind: "message".to_owned(),
            data: json!({
                "type": "user_at",
                "payload": {"text": "fork this", "timestamp": 7}
            }),
        }];

        let messages = session_fork_messages(entries.iter());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["entryId"], id.to_string());
        assert_eq!(messages[0]["text"], "fork this");
    }

    #[tokio::test]
    async fn set_model_clamps_thinking_and_persists_the_effective_level() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.model = "gpt-5.4".to_owned();
        config.api_key_override = Some("test-key".to_owned());
        config.thinking_selection = ThinkingSelection::Level(ThinkingLevel::High);
        let mut session = AgentSession::create(config, store.clone()).unwrap();
        assert_eq!(
            session.thinking_selection(),
            ThinkingSelection::Level(ThinkingLevel::High)
        );

        let model = session.set_model("openai", "gpt-4o-mini").await.unwrap();

        assert_eq!(model["id"], "gpt-4o-mini");
        assert_eq!(session.thinking_selection(), ThinkingSelection::Off);
        assert_eq!(session.request_options.reasoning, None);
        let snapshot = store.load(session.session_id().unwrap()).unwrap();
        let thinking = snapshot
            .active_branch()
            .unwrap()
            .into_iter()
            .rev()
            .find(|entry| entry.kind == "thinking_level_change")
            .unwrap();
        assert_eq!(thinking.data, json!({"thinkingLevel": "off"}));
    }

    #[tokio::test]
    async fn pending_model_switch_clamps_and_persists_the_effective_thinking_level() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.model = "gpt-5.4".to_owned();
        config.api_key_override = Some("test-key".to_owned());
        config.thinking_selection = ThinkingSelection::Level(ThinkingLevel::High);
        let mut session = AgentSession::create(config, store.clone()).unwrap();
        let pending = session.pending_switch_handle();
        pending.request_model("openai", "gpt-4o-mini").unwrap();
        pending.request_thinking(ThinkingSelection::Level(ThinkingLevel::High));

        apply_pending_switches(
            &mut session.provider,
            &mut session.subagent_config,
            &mut session.request_options,
            &mut session.thinking_selection,
            &mut session.configured_reasoning,
            &mut session.credential_type,
            &session.runtime_provider_overrides,
            session.persistence.as_ref(),
            &session.read_snapshot,
            &session.scoped_models,
            &mut session.auto_compaction_enabled,
            &mut session.auto_retry_enabled,
            &pending,
            &mut |_| Ok(()),
        )
        .await
        .unwrap();

        assert_eq!(session.model_info().unwrap()["id"], "gpt-4o-mini");
        assert_eq!(session.thinking_selection(), ThinkingSelection::Off);
        assert!(!pending.has_pending());
        let snapshot = store.load(session.session_id().unwrap()).unwrap();
        let thinking = snapshot
            .active_branch()
            .unwrap()
            .into_iter()
            .rev()
            .find(|entry| entry.kind == "thinking_level_change")
            .unwrap();
        assert_eq!(thinking.data, json!({"thinkingLevel": "off"}));
    }

    #[tokio::test]
    async fn pending_model_cycle_respects_scope_and_wraps_both_directions() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.model = "gpt-4o-mini".to_owned();
        config.api_key_override = Some("test-key".to_owned());
        config.scoped_models = vec![
            ScopedModel {
                provider: "openai".to_owned(),
                model_id: "gpt-4o-mini".to_owned(),
                thinking_level: None,
            },
            ScopedModel {
                provider: "openai".to_owned(),
                model_id: "gpt-5.4".to_owned(),
                thinking_level: None,
            },
        ];
        let mut session = AgentSession::create(config, store.clone()).unwrap();
        let pending = session.pending_switch_handle();

        pending.request_model_cycle(ModelCycleDirection::Backward);
        apply_pending(&mut session, &pending).await;
        assert_eq!(session.model_info().unwrap()["id"], "gpt-5.4");
        let snapshot = store.load(session.session_id().unwrap()).unwrap();
        assert_eq!(
            last_entry(&snapshot, "model_change"),
            json!({"provider": "openai", "modelId": "gpt-5.4"})
        );

        pending.request_model_cycle(ModelCycleDirection::Forward);
        apply_pending(&mut session, &pending).await;
        assert_eq!(session.model_info().unwrap()["id"], "gpt-4o-mini");
        let snapshot = store.load(session.session_id().unwrap()).unwrap();
        assert_eq!(
            last_entry(&snapshot, "model_change"),
            json!({"provider": "openai", "modelId": "gpt-4o-mini"})
        );
        assert!(!pending.has_pending());
    }

    #[tokio::test]
    async fn pending_thinking_cycle_wraps_and_persists_the_effective_level() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.model = "gpt-6.1-sol".to_owned();
        config.api_key_override = Some("test-key".to_owned());
        config.thinking_selection = ThinkingSelection::Level(ThinkingLevel::Max);
        let mut session = AgentSession::create(config, store.clone()).unwrap();
        let pending = session.pending_switch_handle();

        pending.request_thinking_cycle();
        apply_pending(&mut session, &pending).await;

        assert_eq!(
            session.thinking_selection(),
            ThinkingSelection::Level(ThinkingLevel::Low)
        );
        assert_eq!(session.request_options.reasoning, Some(ThinkingLevel::Low));
        assert!(!pending.has_pending());
        let snapshot = store.load(session.session_id().unwrap()).unwrap();
        assert_eq!(
            last_entry(&snapshot, "thinking_level_change"),
            json!({"thinkingLevel": "low"})
        );
    }

    #[tokio::test]
    async fn pending_cycles_apply_in_order_before_auto_toggles() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.model = "gpt-6.1-sol".to_owned();
        config.api_key_override = Some("test-key".to_owned());
        config.thinking_selection = ThinkingSelection::Level(ThinkingLevel::Max);
        config.scoped_models = vec![
            ScopedModel {
                provider: "openai".to_owned(),
                model_id: "gpt-6.1-sol".to_owned(),
                thinking_level: None,
            },
            ScopedModel {
                provider: "openai".to_owned(),
                model_id: "gpt-6-astra".to_owned(),
                thinking_level: None,
            },
        ];
        let mut session = AgentSession::create(config, store.clone()).unwrap();
        let pending = session.pending_switch_handle();

        pending.request_model_cycle(ModelCycleDirection::Forward);
        pending.request_thinking_cycle();
        pending.request_auto_compaction(false);
        pending.request_auto_retry(false);
        apply_pending(&mut session, &pending).await;

        assert_eq!(session.model_info().unwrap()["id"], "gpt-6-astra");
        assert_eq!(
            session.thinking_selection(),
            ThinkingSelection::Level(ThinkingLevel::Low)
        );
        assert!(!session.auto_compaction_enabled());
        assert!(!session.auto_retry_enabled());
        let snapshot = store.load(session.session_id().unwrap()).unwrap();
        let kinds: Vec<_> = snapshot
            .active_branch()
            .unwrap()
            .into_iter()
            .map(|entry| entry.kind.as_str())
            .collect();
        let tail = &kinds[kinds.len().saturating_sub(3)..];
        assert_eq!(
            tail,
            [
                "model_change",
                "thinking_level_change",
                "agent_settings_change"
            ]
        );
        assert_eq!(
            last_entry(&snapshot, "agent_settings_change"),
            json!({"autoCompactionEnabled": false, "autoRetryEnabled": false})
        );
        let settings = persisted_session_settings(&snapshot).unwrap();
        assert!(!settings.auto_compaction_enabled);
        assert!(!settings.auto_retry_enabled);
        assert!(!pending.has_pending());
    }

    #[test]
    fn new_and_resume_clamp_explicit_thinking_to_the_model_levels() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.model = "gpt-4o-mini".to_owned();
        config.thinking_selection = ThinkingSelection::Level(ThinkingLevel::High);

        let memory = AgentSession::new(config.clone()).unwrap();
        assert_eq!(memory.thinking_selection(), ThinkingSelection::Off);

        let id = SessionId::new();
        let created = AgentSession::create_with_id(config.clone(), store.clone(), id).unwrap();
        assert_eq!(created.thinking_selection(), ThinkingSelection::Off);
        drop(created);

        let resumed = AgentSession::resume(config, store, id).unwrap();
        assert_eq!(resumed.thinking_selection(), ThinkingSelection::Off);
    }

    #[tokio::test]
    async fn in_place_fork_restores_branch_model_and_clears_transient_state() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.model = "gpt-5.4".to_owned();
        config.api_key_override = Some("test-key".to_owned());
        config.thinking_selection = ThinkingSelection::Level(ThinkingLevel::High);
        let mut session = AgentSession::create(config, store.clone()).unwrap();
        let id = session.session_id().unwrap();
        let fork_point = store
            .append(
                id,
                "message",
                json!({"type": "user", "payload": "branch from here"}),
            )
            .unwrap();
        session.set_model("openai", "gpt-4o-mini").await.unwrap();
        assert_eq!(session.thinking_selection(), ThinkingSelection::Off);
        session.queue_handle().steer("queued steering");
        session.queue_handle().follow_up("queued follow-up");
        session
            .pending_switch_handle()
            .request_model("openai", "gpt-4o-mini")
            .unwrap();
        session
            .pending_switch_handle()
            .request_thinking(ThinkingSelection::Level(ThinkingLevel::High));
        session.mid_convo_state = crate::agent::MidConvoState {
            system_prompt: Some("previous prompt".to_owned()),
            tools: Vec::new(),
        };

        let result = session
            .fork_session(Some(fork_point.id), SessionForkPosition::At)
            .await
            .unwrap();

        assert_eq!(result.session_id, session.session_id().unwrap());
        assert_eq!(session.model_info().unwrap()["id"], "gpt-5.4");
        assert_eq!(
            session.thinking_selection(),
            ThinkingSelection::Level(ThinkingLevel::High)
        );
        let queue = session.queue_handle().snapshot();
        assert!(queue.steering.is_empty());
        assert!(queue.follow_up.is_empty());
        assert!(!session.pending_switch_handle().has_pending());
        assert!(session.mid_convo_state.system_prompt.is_none());
        assert!(session.mid_convo_state.tools.is_empty());
    }

    #[tokio::test]
    async fn fork_before_accepts_user_at_entries() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let config = run_config(directory.path());
        let mut session = AgentSession::create(config, store.clone()).unwrap();
        let id = session.session_id().unwrap();
        let entry = store
            .append(
                id,
                "message",
                json!({
                    "type": "user_at",
                    "payload": {"text": "fork from user_at", "timestamp": 1}
                }),
            )
            .unwrap();

        let result = session
            .fork_session(Some(entry.id), SessionForkPosition::Before)
            .await
            .unwrap();

        assert_eq!(result.selected_text.as_deref(), Some("fork from user_at"));
        assert!(result.selected_images.is_empty());
    }

    #[test]
    fn labels_persist_resume_and_appear_in_read_snapshots() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let config = run_config(directory.path());
        let mut session = AgentSession::create(config.clone(), store.clone()).unwrap();
        let id = session.session_id().unwrap();
        let message = store
            .append(id, "message", json!({"type": "user", "payload": "hello"}))
            .unwrap();

        session
            .set_entry_label(message.id, Some("checkpoint".to_owned()))
            .unwrap();

        let stored = store.load(id).unwrap();
        let label_entry = stored.active_branch().unwrap().pop().unwrap();
        assert_eq!(label_entry.kind, "label");
        assert_eq!(label_entry.data["targetId"], json!(message.id.to_string()));
        assert_eq!(label_entry.data["label"], json!("checkpoint"));

        let view = session.session_read_handle().unwrap().load().unwrap();
        let label = &view.labels[&message.id.to_string()];
        assert_eq!(label.label, "checkpoint");
        assert_eq!(label.timestamp_ms, label_entry.created_at_ms);
        assert_eq!(view.fork_messages.len(), 1);
        assert_eq!(view.stats.total_messages, 1);
        let node = view
            .tree
            .iter()
            .find(|node| node["entry"]["id"] == json!(message.id.to_string()))
            .unwrap();
        assert_eq!(node["label"], json!("checkpoint"));
        assert_eq!(
            node["labelTimestamp"],
            json!(pi_iso_timestamp(label_entry.created_at_ms).unwrap())
        );

        let mut resumed = AgentSession::resume(config, store.clone(), id).unwrap();
        let resumed_view = resumed.session_read_handle().unwrap().load_flat().unwrap();
        assert_eq!(
            resumed_view.labels[&message.id.to_string()].label,
            "checkpoint"
        );

        resumed.set_entry_label(message.id, None).unwrap();
        assert!(store.load(id).unwrap().labels().is_empty());
    }

    #[tokio::test]
    async fn fork_restores_only_labels_for_entries_on_the_branch() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let config = run_config(directory.path());
        let mut session = AgentSession::create(config, store.clone()).unwrap();
        let id = session.session_id().unwrap();
        let first = store
            .append(id, "message", json!({"type": "user", "payload": "first"}))
            .unwrap();
        session
            .set_entry_label(first.id, Some("first label".to_owned()))
            .unwrap();
        let second = store
            .append(id, "message", json!({"type": "user", "payload": "second"}))
            .unwrap();
        session
            .set_entry_label(second.id, Some("second label".to_owned()))
            .unwrap();
        let third = store
            .append(id, "message", json!({"type": "user", "payload": "third"}))
            .unwrap();
        session
            .set_entry_label(third.id, Some("off branch".to_owned()))
            .unwrap();

        let fork = session
            .fork_session(Some(second.id), SessionForkPosition::At)
            .await
            .unwrap();
        let branch = store.load(fork.session_id).unwrap();
        let labels = branch.labels();
        assert_eq!(labels.len(), 2);
        assert!(!labels.values().any(|label| label.label == "off branch"));
        let branch_first = branch
            .entries
            .iter()
            .find(|entry| entry.data["payload"] == json!("first"))
            .unwrap();
        let branch_second = branch
            .entries
            .iter()
            .find(|entry| entry.data["payload"] == json!("second"))
            .unwrap();
        assert_eq!(labels[&branch_first.id].label, "first label");
        assert_eq!(labels[&branch_second.id].label, "second label");
        assert_ne!(branch_first.id, first.id);
        assert_eq!(branch.entries.last().unwrap().kind, "label");
    }

    #[test]
    fn labels_require_a_target_on_the_active_branch() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let config = run_config(directory.path());
        let mut session = AgentSession::create(config, store.clone()).unwrap();
        let id = session.session_id().unwrap();
        let first = store
            .append(id, "message", json!({"type": "user", "payload": "first"}))
            .unwrap();
        let second = store
            .append(id, "message", json!({"type": "user", "payload": "second"}))
            .unwrap();
        store.fork(id, first.id).unwrap();

        let error = session
            .set_entry_label(second.id, Some("off branch".to_owned()))
            .unwrap_err();
        assert!(error.to_string().contains("not on the active branch"));
    }

    #[test]
    fn reload_context_files_rebuilds_the_next_prompt() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("AGENTS.md"), "first instructions\n").unwrap();
        let mut config = run_config(&workspace);
        config.no_context_files = false;
        config.system_prompt = Some("base prompt".to_owned());
        config.append_system_prompt = vec!["appended prompt".to_owned()];
        config.agent_user_dir = workspace.join(".vanora/agents");
        let mut session = AgentSession::new(config).unwrap();

        let prompt = session.system_prompt_with_skills();
        assert!(prompt.contains("base prompt"));
        assert!(prompt.contains("appended prompt"));
        assert!(prompt.contains("first instructions"));
        assert!(!session.reload_context_files().unwrap());

        std::fs::write(workspace.join("AGENTS.md"), "second instructions\n").unwrap();
        assert!(session.reload_context_files().unwrap());
        let prompt = session.system_prompt_with_skills();
        assert!(prompt.contains("second instructions"));
        assert!(!prompt.contains("first instructions"));
        assert!(prompt.contains("appended prompt"));
        assert!(
            session
                .subagent_config
                .system_prompt
                .contains("second instructions")
        );
        assert!(!session.reload_context_files().unwrap());

        let mut disabled = run_config(&workspace);
        disabled.no_context_files = true;
        let mut disabled = AgentSession::new(disabled).unwrap();
        assert!(!disabled.reload_context_files().unwrap());
        assert!(
            !disabled
                .system_prompt_with_skills()
                .contains("second instructions")
        );
    }

    #[test]
    fn session_credential_type_prefers_the_resolved_kind_and_never_guesses_an_explicit_key() {
        assert_eq!(
            session_credential_type("openai", false, Some("oauth")).unwrap(),
            Some("oauth".to_owned())
        );
        assert_eq!(
            session_credential_type("openai", true, Some("oauth")).unwrap(),
            None,
            "an explicit API key replaces the stored credential, so its kind stays unknown"
        );
    }

    #[test]
    fn model_info_adds_the_credential_kind_only_when_it_is_known() {
        let known = model_info_value(
            "openai",
            "gpt-4o-mini",
            Some("openai-responses"),
            Some("oauth"),
        )
        .unwrap();
        assert_eq!(known["id"], "gpt-4o-mini");
        assert_eq!(known["api"], "openai-responses");
        assert_eq!(known["credentialType"], "oauth");

        let unknown =
            model_info_value("openai", "gpt-4o-mini", Some("openai-responses"), None).unwrap();
        assert_eq!(unknown["id"], "gpt-4o-mini");
        assert!(unknown.get("credentialType").is_none());
    }

    #[test]
    fn session_model_info_omits_the_credential_kind_for_an_explicit_api_key() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = run_config(directory.path());
        config.api_key_override = Some("test-key".to_owned());
        let session = AgentSession::new(config).unwrap();

        let info = session.model_info().unwrap();
        assert_eq!(info["id"], "gpt-4o-mini");
        assert!(info.get("credentialType").is_none());
    }
}

#[cfg(test)]
mod model_cycle_tests {
    use super::*;

    #[test]
    fn backward_cycle_returns_the_previous_model_and_wraps() {
        let models = ["model-a", "model-b", "model-c"];

        let previous = model_cycle_index(models.len(), Some(1), ModelCycleDirection::Backward)
            .map(|index| models[index]);
        assert_eq!(previous, Some("model-a"));

        let wrapped = model_cycle_index(models.len(), Some(0), ModelCycleDirection::Backward)
            .map(|index| models[index]);
        assert_eq!(wrapped, Some("model-c"));

        let forward = model_cycle_index(models.len(), Some(2), ModelCycleDirection::Forward)
            .map(|index| models[index]);
        assert_eq!(forward, Some("model-a"));

        assert_eq!(
            model_cycle_index(1, Some(0), ModelCycleDirection::Backward),
            None
        );
    }

    #[test]
    fn backward_cycle_clamps_thinking_to_the_previous_model_levels() {
        let previous_model_levels = ["off", "minimal", "low"];
        assert_eq!(clamp_thinking_level("high", &previous_model_levels), "low");
        assert_eq!(clamp_thinking_level("xhigh", &previous_model_levels), "low");
        assert_eq!(clamp_thinking_level("off", &previous_model_levels), "off");
        assert_eq!(clamp_thinking_level("high", &["off"]), "off");
    }

    fn scoped(provider: &str, model_id: &str) -> ScopedModel {
        ScopedModel {
            provider: provider.to_owned(),
            model_id: model_id.to_owned(),
            thinking_level: None,
        }
    }

    #[test]
    fn scoped_cycle_walks_only_scoped_models_and_wraps_both_directions() {
        let models = [
            scoped("anthropic", "claude-sonnet-4-5"),
            scoped("openai", "gpt-6.1-sol"),
            scoped("google", "gemini-4-argon"),
        ];

        let forward = scoped_model_cycle_index(
            &models,
            "openai",
            "gpt-6.1-sol",
            ModelCycleDirection::Forward,
        )
        .map(|index| models[index].model_id.as_str());
        assert_eq!(forward, Some("gemini-4-argon"));

        let forward_wrap = scoped_model_cycle_index(
            &models,
            "google",
            "gemini-4-argon",
            ModelCycleDirection::Forward,
        )
        .map(|index| models[index].model_id.as_str());
        assert_eq!(forward_wrap, Some("claude-sonnet-4-5"));

        let backward = scoped_model_cycle_index(
            &models,
            "openai",
            "gpt-6.1-sol",
            ModelCycleDirection::Backward,
        )
        .map(|index| models[index].model_id.as_str());
        assert_eq!(backward, Some("claude-sonnet-4-5"));

        let backward_wrap = scoped_model_cycle_index(
            &models,
            "anthropic",
            "claude-sonnet-4-5",
            ModelCycleDirection::Backward,
        )
        .map(|index| models[index].model_id.as_str());
        assert_eq!(backward_wrap, Some("gemini-4-argon"));
    }

    #[test]
    fn scoped_cycle_enters_at_either_end_when_the_current_model_is_outside_the_scope() {
        let models = [scoped("anthropic", "a"), scoped("openai", "b")];

        let forward =
            scoped_model_cycle_index(&models, "other", "outside", ModelCycleDirection::Forward);
        assert_eq!(forward, Some(0));

        let backward =
            scoped_model_cycle_index(&models, "other", "outside", ModelCycleDirection::Backward);
        assert_eq!(backward, Some(1));

        let single = [scoped("anthropic", "a")];
        assert_eq!(
            scoped_model_cycle_index(&single, "anthropic", "a", ModelCycleDirection::Forward),
            None
        );
        assert_eq!(
            scoped_model_cycle_index(&single, "other", "outside", ModelCycleDirection::Backward),
            Some(0)
        );
    }

    #[test]
    fn scoped_thinking_override_is_clamped_to_the_target_model() {
        let target_levels = ["off", "minimal", "low"];
        assert_eq!(clamp_thinking_level("high", &target_levels), "low");
        assert_eq!(clamp_thinking_level("xhigh", &target_levels), "low");
        assert_eq!(clamp_thinking_level("max", &["off", "minimal"]), "minimal");
        assert_eq!(clamp_thinking_level("off", &target_levels), "off");
    }
}

#[cfg(test)]
mod branch_navigation_tests {
    use std::collections::BTreeMap;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};

    use anyhow::Result;
    use serde_json::json;

    use super::*;
    use crate::{
        ProviderHttpRequest, ProviderHttpResponse, ProviderResponse, ProviderResponseBody,
        ProviderTransport,
    };

    fn run_config(directory: &Path) -> RunConfig {
        RunConfig {
            provider: "openai".parse().unwrap(),
            api: Some(ProviderApi::OpenAiResponses),
            model: "gpt-4o-mini".into(),
            api_key: "test-key".into(),
            api_key_override: None,
            base_url_override: None,
            base_url: None,
            google_cloud_project: None,
            google_cloud_location: None,
            tool_dir: directory.to_path_buf(),
            no_context_files: true,
            system_prompt: None,
            append_system_prompt: Vec::new(),
            agent_user_dir: directory.join("user-agents"),
            agent_project_dir: directory.join("project-agents"),
            request_options: Default::default(),
            thinking_selection: ThinkingSelection::Unspecified,
            permission_mode: Default::default(),
            permission_preset: None,
            tool_execution_mode: Default::default(),
            mcp: Default::default(),
            scoped_models: Vec::new(),
        }
    }

    fn summary_sse(text: &str) -> String {
        let events = [
            json!({
                "type": "response.created",
                "response": {"id": "resp_summary", "model": "gpt-4o-mini"},
            }),
            json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {"type": "message", "id": "msg_summary"},
            }),
            json!({
                "type": "response.output_text.delta",
                "output_index": 0,
                "content_index": 0,
                "delta": text,
            }),
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_summary",
                    "status": "completed",
                    "model": "gpt-4o-mini",
                    "usage": {
                        "input_tokens": 100,
                        "output_tokens": 20,
                        "total_tokens": 120,
                    },
                },
            }),
        ];
        let mut body = events
            .iter()
            .map(|event| format!("data: {}\n\n", serde_json::to_string(event).unwrap()))
            .collect::<String>();
        body.push_str("data: [DONE]\n\n");
        body
    }

    struct SummaryTransport {
        requests: Mutex<Vec<ProviderHttpRequest>>,
        body: Vec<u8>,
    }

    impl SummaryTransport {
        fn new(summary: &str) -> Self {
            Self {
                requests: Mutex::new(Vec::new()),
                body: summary_sse(summary).into_bytes(),
            }
        }
    }

    impl ProviderTransport for SummaryTransport {
        fn send<'a>(
            &'a self,
            request: ProviderHttpRequest,
        ) -> Pin<Box<dyn Future<Output = Result<ProviderHttpResponse>> + Send + 'a>> {
            self.requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(request);
            let body = self.body.clone();
            Box::pin(async move {
                let (sender, response_body) = ProviderResponseBody::channel(1);
                sender
                    .send(Ok(body))
                    .await
                    .map_err(|_| anyhow::anyhow!("summary response receiver dropped"))?;
                drop(sender);
                Ok(ProviderHttpResponse {
                    metadata: ProviderResponse {
                        status: 200,
                        status_text: None,
                        headers: BTreeMap::new(),
                    },
                    body: response_body,
                })
            })
        }
    }

    fn append_message(session: &mut AgentSession, message: model::Message) -> SessionEntry {
        let entry = append_session_entry(
            session.persistence.as_ref(),
            &session.read_snapshot,
            "message",
            serde_json::to_value(&message).unwrap(),
        )
        .unwrap();
        session.messages.push(message);
        entry
    }

    fn user(text: &str, timestamp: u64) -> model::Message {
        model::Message::UserAt {
            text: text.to_owned(),
            timestamp,
        }
    }

    fn assistant(text: &str, _timestamp: u64) -> model::Message {
        model::Message::Assistant {
            text: text.to_owned(),
            tool_calls: Vec::new(),
            usage: None,
            stop_reason: Some("stop".to_owned()),
            response_id: None,
            replay: None,
        }
    }

    #[tokio::test]
    async fn navigate_to_user_message_with_summary_persists_from_id_usage_and_editor_text() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path().join("data"));
        let transport = Arc::new(SummaryTransport::new("## Goal\nShip the branch summary"));
        let mut config = run_config(directory.path());
        config.request_options.http_transport = Some(transport.clone());
        let mut session = AgentSession::create(config, store.clone()).unwrap();
        let session_id = session.session_id().unwrap();

        let first = append_message(&mut session, user("first prompt", 1));
        let mut assistant_one = assistant("working", 2);
        if let model::Message::Assistant { tool_calls, .. } = &mut assistant_one {
            tool_calls.push(model::ToolCall {
                id: "call_read".to_owned(),
                name: "read".to_owned(),
                input: json!({"path": "src/lib.rs"}),
                arguments_error: None,
            });
        }
        append_message(&mut session, assistant_one);
        append_message(&mut session, user("second prompt", 3));
        let old_leaf = append_message(&mut session, assistant("abandoned", 4));

        let result = session
            .navigate_tree(
                first.id,
                NavigateTreeOptions {
                    summarize: true,
                    custom_instructions: Some("Focus on files".to_owned()),
                    replace_instructions: false,
                    label: Some("branch context".to_owned()),
                },
            )
            .await
            .unwrap();

        assert_eq!(result.editor_text.as_deref(), Some("first prompt"));
        let summary_entry = result.summary_entry.expect("summary entry");
        let data = BranchSummaryData::from_entry(&summary_entry).expect("branch summary data");
        assert_eq!(data.from_id, old_leaf.id.to_string());
        assert_eq!(summary_entry.parent_id, None);
        assert!(data.summary.starts_with(
            "The user explored a different conversation branch before returning here."
        ));
        assert!(data.summary.contains("Ship the branch summary"));
        let usage = data.usage.expect("summary usage");
        assert_eq!(usage["input_tokens"], 100);
        assert_eq!(usage["output_tokens"], 20);
        assert_eq!(usage["total_tokens"], 120);
        assert_eq!(
            data.details.expect("summary details")["readFiles"],
            json!(["src/lib.rs"])
        );

        let snapshot = store.load(session_id).unwrap();
        assert_eq!(snapshot.labels()[&summary_entry.id].label, "branch context");
        assert_eq!(
            snapshot.active_leaf,
            snapshot.entries.last().map(|entry| entry.id)
        );
        assert_eq!(
            snapshot.entries.last().map(|entry| entry.kind.as_str()),
            Some("label")
        );

        let requests = transport
            .requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(requests.len(), 1);
        let body = String::from_utf8(requests[0].body.clone().unwrap()).unwrap();
        assert!(body.contains("Create a structured summary of this conversation branch"));
        assert!(body.contains("Additional focus: Focus on files"));
        // The target entry is the common ancestor, so Pi summarizes only the
        // abandoned entries after it.
        assert!(body.contains("second prompt"));
        drop(requests);

        assert_eq!(session.messages.len(), 1);
        let model::Message::UserAt { text, .. } = &session.messages[0] else {
            panic!("expected branch summary context message");
        };
        assert!(text.starts_with(
            "The following is a summary of a branch that this conversation came back from:"
        ));
        assert!(text.contains("Ship the branch summary"));

        let read = session.session_read_handle().unwrap().load_flat().unwrap();
        assert_eq!(read.messages.len(), 1);
        assert_eq!(read.messages[0]["type"], "branch_summary");
        assert_eq!(read.messages[0]["payload"]["summary"], data.summary);

        let resumed =
            AgentSession::resume(run_config(directory.path()), store, session_id).unwrap();
        assert_eq!(resumed.messages.len(), 1);
        let model::Message::UserAt { text, .. } = &resumed.messages[0] else {
            panic!("expected resumed branch summary context message");
        };
        assert!(text.contains("The following is a summary of a branch"));
        assert!(text.contains("Ship the branch summary"));
    }

    #[tokio::test]
    async fn navigate_without_summary_moves_to_target_and_labels_it() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path().join("data"));
        let mut session =
            AgentSession::create(run_config(directory.path()), store.clone()).unwrap();
        let session_id = session.session_id().unwrap();

        let first = append_message(&mut session, user("first prompt", 1));
        let answer = append_message(&mut session, assistant("answer", 2));
        let entry_count = store.load(session_id).unwrap().entries.len();

        let no_op = session
            .navigate_tree(answer.id, NavigateTreeOptions::default())
            .await
            .unwrap();
        assert_eq!(no_op, NavigateTreeResult::default());
        assert_eq!(store.load(session_id).unwrap().entries.len(), entry_count);

        let result = session
            .navigate_tree(
                first.id,
                NavigateTreeOptions {
                    label: Some("bookmark".to_owned()),
                    ..NavigateTreeOptions::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(result.editor_text.as_deref(), Some("first prompt"));
        assert!(result.summary_entry.is_none());
        assert!(session.messages.is_empty());

        let snapshot = store.load(session_id).unwrap();
        assert!(
            !snapshot
                .entries
                .iter()
                .any(|entry| entry.kind == BRANCH_SUMMARY_ENTRY_KIND)
        );
        let label_entry = snapshot.entries.last().expect("label entry");
        assert_eq!(label_entry.kind, "label");
        assert_eq!(label_entry.data["targetId"], json!(first.id.to_string()));
        assert_eq!(snapshot.labels()[&first.id].label, "bookmark");
        assert_eq!(snapshot.active_leaf, Some(label_entry.id));
    }

    #[tokio::test]
    async fn navigate_to_root_without_summary_resets_the_leaf() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = AgentSession::new(run_config(directory.path())).unwrap();
        let first = append_session_entry(
            session.persistence.as_ref(),
            &session.read_snapshot,
            "message",
            serde_json::to_value(user("root prompt", 1)).unwrap(),
        )
        .unwrap();
        let _answer = append_session_entry(
            session.persistence.as_ref(),
            &session.read_snapshot,
            "message",
            serde_json::to_value(assistant("answer", 2)).unwrap(),
        )
        .unwrap();

        let result = session
            .navigate_tree(first.id, NavigateTreeOptions::default())
            .await
            .unwrap();
        assert_eq!(result.editor_text.as_deref(), Some("root prompt"));
        assert!(session.messages.is_empty());
        assert_eq!(
            session
                .read_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .active_leaf,
            None
        );
    }

    #[tokio::test]
    async fn navigate_refuses_while_running_or_compacting() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = AgentSession::new(run_config(directory.path())).unwrap();
        let target = EntryId::new();

        let run = session
            .queue
            .start(QueueRunState::Prompt, CancellationToken::new())
            .unwrap();
        let error = session
            .navigate_tree(target, NavigateTreeOptions::default())
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Wait for the current response to finish"),
            "{error:#}"
        );
        drop(run);

        session.compaction_active.store(true, Ordering::Release);
        let error = session
            .navigate_tree(target, NavigateTreeOptions::default())
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Wait for the current compaction or tree navigation"),
            "{error:#}"
        );
        session.compaction_active.store(false, Ordering::Release);
    }
    #[tokio::test]
    async fn manual_compaction_persists_a_pi_compaction_entry_and_resumes_identically() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path().join("data"));
        let transport = Arc::new(SummaryTransport::new("## Goal\nKeep the checkpoint"));
        let mut config = run_config(directory.path());
        config.request_options.http_transport = Some(transport);
        let mut session = AgentSession::create(config.clone(), store.clone()).unwrap();
        let id = session.session_id().unwrap();
        let first = append_message(&mut session, user("first prompt", 1));
        let second = append_message(&mut session, assistant("answer", 2));
        // Retain only the final assistant message so the checkpoint exercises
        // both the summarized prefix and the entry-ID boundary mapping.
        session.compaction_settings.keep_recent_tokens = 1;

        let result = session.compact(None).await.unwrap();

        let snapshot = store.load(id).unwrap();
        let branch = snapshot.active_branch().unwrap();
        let compaction = branch
            .iter()
            .find(|entry| entry.kind == COMPACTION_ENTRY_KIND)
            .expect("persisted compaction entry");
        let expected_summary = result.summary.clone().expect("local summary");
        assert_eq!(compaction.data["summary"], json!(expected_summary));
        assert_eq!(compaction.data["tokensBefore"], json!(result.tokens_before));
        assert_eq!(
            compaction.data["firstKeptEntryId"],
            json!(second.id.to_string())
        );
        assert_eq!(compaction.data["fromHook"], json!(false));
        assert_eq!(
            compaction.data["usage"],
            serde_json::to_value(result.usage.clone().expect("summary usage")).unwrap()
        );
        assert_eq!(compaction.parent_id, Some(second.id));
        assert!(!branch.iter().any(|entry| {
            entry.kind == "message"
                && entry
                    .data
                    .get("payload")
                    .and_then(|payload| payload.get("stop_reason"))
                    .and_then(Value::as_str)
                    .is_some_and(|reason| reason.starts_with("vanora_"))
        }));
        assert_ne!(first.id, second.id);

        let expected_messages = serde_json::to_value(&session.messages).unwrap();
        let identity = session.provider.history_identity();
        let expected_checkpoint = agent::context_checkpoint_index(&session.messages, identity);
        let expected_context = serde_json::to_value(agent::context_projection(
            &session.messages,
            identity,
            &session.retry_excluded_messages,
        ))
        .unwrap();
        drop(session);

        let resumed = AgentSession::resume(config, store.clone(), id).unwrap();
        assert_eq!(resumed.messages.len(), 3);
        assert_eq!(
            serde_json::to_value(&resumed.messages).unwrap(),
            expected_messages
        );
        let identity = resumed.provider.history_identity();
        assert_eq!(
            agent::context_checkpoint_index(&resumed.messages, identity),
            expected_checkpoint
        );
        assert_eq!(
            serde_json::to_value(agent::context_projection(
                &resumed.messages,
                identity,
                &resumed.retry_excluded_messages,
            ))
            .unwrap(),
            expected_context
        );

        let view = resumed.session_read_handle().unwrap().load_flat().unwrap();
        assert_eq!(view.message_count, 3);
        assert_eq!(view.messages.len(), 3);
        assert_eq!(
            view.messages[2]["payload"]["stop_reason"],
            json!(crate::model::COMPACTION_CHECKPOINT_STOP_REASON)
        );
        assert_eq!(view.fork_messages.len(), 1);
        assert_eq!(view.fork_messages[0]["text"], json!("first prompt"));
    }

    #[tokio::test]
    async fn legacy_checkpoint_message_entries_still_resume() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path().join("data"));
        let config = run_config(directory.path());
        let session = AgentSession::create(config.clone(), store.clone()).unwrap();
        let id = session.session_id().unwrap();
        store
            .append(
                id,
                "message",
                json!({"type": "user", "payload": "earlier prompt"}),
            )
            .unwrap();
        store
            .append(
                id,
                "message",
                json!({"type": "assistant", "payload": {"text": "earlier answer", "tool_calls": []}}),
            )
            .unwrap();
        let checkpoint = json!({
            "version": 1,
            "summary": "Legacy checkpoint summary",
            "tokensBefore": 12_345,
            "retainedMessages": 1,
            "retainedSourceStart": 1,
            "usage": {
                "input_tokens": 10,
                "output_tokens": 5,
                "cache_read_tokens": 0,
                "cache_write_tokens": 0,
                "total_tokens": 15
            }
        })
        .to_string();
        store
            .append(
                id,
                "message",
                json!({
                    "type": "assistant",
                    "payload": {
                        "text": "",
                        "tool_calls": [],
                        "stop_reason": crate::model::COMPACTION_CHECKPOINT_STOP_REASON,
                        "response_id": checkpoint
                    }
                }),
            )
            .unwrap();
        drop(session);

        let resumed = AgentSession::resume(config, store.clone(), id).unwrap();

        assert_eq!(resumed.messages.len(), 3);
        let identity = resumed.provider.history_identity();
        assert_eq!(
            agent::context_checkpoint_index(&resumed.messages, identity),
            Some(2)
        );
        let context = agent::context_projection(
            &resumed.messages,
            identity,
            &resumed.retry_excluded_messages,
        );
        let [
            model::Message::User(summary),
            model::Message::Assistant { text, .. },
        ] = context.as_slice()
        else {
            panic!("expected compaction summary and retained assistant: {context:?}");
        };
        assert!(summary.contains("Legacy checkpoint summary"));
        assert_eq!(text, "earlier answer");
    }
}
