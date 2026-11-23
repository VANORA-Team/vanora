//! Shared runtime for the Vanora command-line application.

mod agent;
mod auto_review;
pub mod classifier;
mod classifier_cloudflare_system_one;
mod classifier_llama_cpp;
mod classifier_openai_decisions;
mod classifier_transport;
mod classifier_typesafe;
mod codemode;
mod codemode_declarations;
mod context_files;
pub mod daemon;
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
mod model_selection;
pub mod notification;
pub mod permissions;
pub mod pi_events;
pub mod plugins;
mod prompt_templates;
mod provider;
mod queue;
mod sandbox;
pub use sandbox::admin as sandbox_admin;
mod session_history;
mod session_read;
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
mod tool_shell;
pub mod tools;

use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{fmt, str::FromStr};
use tokio::sync::watch;

use crate::model_selection::{
    AgentSettings, agent_settings_value, apply_pending_switches, clamp_thinking_level,
    configured_model_for_selection, configured_model_snapshot, merge_provider_request_options,
    model_info_value, model_record_for_identity, next_cycle_target, next_thinking_level,
    normalized_thinking_selection, persisted_session_settings, persisted_thinking_selection,
    prepare_model_switch, session_credential_type, supported_thinking_levels, thinking_level_name,
    thinking_selection_entry, thinking_selection_from_name,
};
use crate::permissions::{
    Boundary, DecisionAction, PermissionCall, PermissionPreset, PermissionRules, PlanState,
    SandboxMode, SessionPermissions, decide,
};
use crate::queue::QueueRunState;
use crate::sandbox::{SandboxCommandExecutor, SandboxExecutorConfig};
use crate::session_read::{SessionNameState, compute_session_stats};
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
pub use goal::{Goal, GoalPolicy, GoalState, GoalStatus};
pub use interaction::{
    InteractionClient, InteractionEvent, InteractionIdAllocator, InteractionKind,
    InteractionReceiver, InteractionRequest, InteractionResponse, PermissionDecision, PlanDecision,
};
pub use mcp::{McpAuthConfig, McpConfig, McpServerConfig, McpToolExposure};
/// Session-only payload that lets the TUI replay an RPC `!` command as a bash box.
pub const RPC_BASH_DATA_FIELD: &str = "vanoraBash";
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
pub(crate) use model_selection::apply_thinking_selection;
pub use model_selection::{PersistedModelSelection, persisted_model_selection};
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
pub use provider::{configure_http_idle_timeout, http_client_builder, http_idle_timeout_ms};
pub use queue::AgentQueueHandle;
pub use session_history::{SessionHistoryPage, session_history_page};
pub(crate) use session_read::{CompactionActivityGuard, SessionReadSource};
pub use session_read::{
    SessionNameHandle, SessionReadHandle, SessionReadSnapshot, SessionStatsSnapshot,
    SessionStatsTokens, SessionTreeOrder,
};
pub use settings::{
    CompactionModelOverride, DEFAULT_HTTP_IDLE_TIMEOUT_MS, ProviderRetrySettings, VanoraSettings,
    clear_enabled_models, clear_enabled_models_at, format_http_idle_timeout, http_idle_timeout_at,
    persist_anthropic_extra_usage_warning_at, persist_enabled_models, persist_enabled_models_at,
    persist_http_idle_timeout_at, persist_install_telemetry_at, persist_model_thinking_level_at,
    persist_preferred_transport_at, read_anthropic_extra_usage_warning_at,
    read_install_telemetry_at, read_model_thinking_levels_at, read_preferred_transport_at,
    user_settings_path,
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
    AppendedSessionEntry, BRANCH_SUMMARY_ENTRY_KIND, BranchSummaryData, COMPACTION_ENTRY_KIND,
    CompactionEntryData, EntryId, SessionEntry, SessionEntryLabel, SessionError, SessionId,
    SessionMetadata, SessionSnapshot, SessionStore,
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
    /// Permission preset. When set, it selects the sandbox and approval
    /// behavior. `None` keeps `permission_mode`.
    pub permission_preset: Option<crate::permissions::PermissionPreset>,
    /// Scheduling policy for calls in one assistant response. Parallel is the Pi default.
    pub tool_execution_mode: ToolExecutionMode,
    /// User-configured MCP stdio servers connected for this session.
    pub mcp: McpConfig,
    /// Models available to model cycling. Empty keeps every authenticated
    /// model in the cycle.
    pub scoped_models: Vec<ScopedModel>,
    /// Resize images to the active model's configured limits before sending
    /// them. `false` leaves model-specific resize options unset.
    pub auto_resize_images: bool,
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
        let model_config = ModelConfig::load_default_shared()?;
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
            system_prompt: agent::default_system_prompt().to_owned(),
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

    let model_config = ModelConfig::load_default_shared()?;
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
#[allow(clippy::large_enum_variant)]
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
            &self.permissions.context(boundary),
        );
        if decision.action != DecisionAction::Allow {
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
    /// Sandbox mode the current command executor was built for, so plan-mode
    /// transitions rebuild it only when the effective mode changes.
    command_executor_sandbox_mode: SandboxMode,
    messages: Vec<model::Message>,
    /// The last context estimate, kept so repeated stat reads during a turn do
    /// not rebuild the tool loadout and system prompt.
    context_usage_cache: Mutex<Option<ContextUsageCache>>,
    #[cfg(test)]
    context_usage_computations: AtomicUsize,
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
    /// Runtime-toggleable model image resizing; shared so a setting update can
    /// take effect without rebuilding the session.
    auto_resize_images: Arc<AtomicBool>,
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

/// Inputs that change the token estimate besides the conversation itself.
/// Tools are keyed without the message count so a new message can reuse the
/// loadout built for the previous estimate of the same model.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ToolsRevision {
    mcp_definitions: usize,
    mcp_deferred: bool,
    plugin_tools: usize,
    allowed_tools: u64,
    codemode_mode: CodeModeMode,
    codemode_inline_budget: Option<usize>,
}

struct ContextUsageCache {
    identity: (String, String, String),
    context_window: u64,
    tools_revision: ToolsRevision,
    messages_len: usize,
    excluded: Vec<usize>,
    tool_specs: Vec<model::ToolSpec>,
    value: Value,
}

fn excluded_matches(cached: &[usize], current: &std::collections::HashSet<usize>) -> bool {
    cached.len() == current.len() && cached.iter().all(|index| current.contains(index))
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

/// Whether a completed turn produced at least one successful tool result.
///
/// Activity comes from Pi's camelCase `isError` field on each tool result, not
/// from the tool-call count: a turn whose calls were all rejected or failed
/// made no observable progress.
fn turn_had_tool_activity(tool_results: &[Value]) -> bool {
    tool_results
        .iter()
        .any(|result| result.get("isError").and_then(Value::as_bool) == Some(false))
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
    /// Whether the session file exists. New sessions keep their header and
    /// setup entries in `read_snapshot` until the first user or assistant
    /// message, matching Pi's lazy session files.
    persisted: AtomicBool,
    /// The session file this handle wrote with its last append. `read_snapshot`
    /// is current only while the file still has exactly this state.
    appended: Mutex<Option<AppendedSnapshotState>>,
    #[cfg(test)]
    loads: AtomicUsize,
}

/// File state produced by one append, used to reuse `read_snapshot` while it is
/// still the newest write to the session file.
#[derive(Clone, Copy)]
struct AppendedSnapshotState {
    len: u64,
    modified: Option<SystemTime>,
    entry_count: usize,
    active_leaf: Option<EntryId>,
}

impl Persistence {
    fn pending(store: SessionStore, id: SessionId) -> Self {
        Self {
            store,
            id,
            persisted: AtomicBool::new(false),
            appended: Mutex::new(None),
            #[cfg(test)]
            loads: AtomicUsize::new(0),
        }
    }

    fn existing(store: SessionStore, id: SessionId) -> Self {
        Self {
            store,
            id,
            persisted: AtomicBool::new(true),
            appended: Mutex::new(None),
            #[cfg(test)]
            loads: AtomicUsize::new(0),
        }
    }

    fn is_persisted(&self) -> bool {
        self.persisted.load(Ordering::Acquire)
    }

    fn snapshot(
        &self,
        read_snapshot: &Arc<Mutex<vanora_session::SessionSnapshot>>,
    ) -> Result<vanora_session::SessionSnapshot> {
        if self.is_persisted() {
            if let Some(snapshot) = self.appended_snapshot(read_snapshot) {
                return Ok(snapshot);
            }
            #[cfg(test)]
            self.loads.fetch_add(1, Ordering::Relaxed);
            return Ok(self.store.load(self.id)?);
        }
        Ok(read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone())
    }

    /// Return the in-memory copy while it still describes the file this handle
    /// last appended to. A file length or timestamp this handle did not write
    /// means another writer changed the session, so the caller must reload.
    fn appended_snapshot(
        &self,
        read_snapshot: &Arc<Mutex<vanora_session::SessionSnapshot>>,
    ) -> Option<vanora_session::SessionSnapshot> {
        let appended = self
            .appended
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .copied()?;
        let metadata = std::fs::metadata(self.store.session_path(self.id)).ok()?;
        if metadata.len() != appended.len || metadata.modified().ok() != appended.modified {
            return None;
        }
        let snapshot = read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if snapshot.entries.len() != appended.entry_count
            || snapshot.active_leaf != appended.active_leaf
        {
            return None;
        }
        Some(snapshot.clone())
    }

    fn remember_appended(&self, read_snapshot: &Arc<Mutex<vanora_session::SessionSnapshot>>) {
        let Ok(metadata) = std::fs::metadata(self.store.session_path(self.id)) else {
            return;
        };
        let snapshot = read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *self
            .appended
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(AppendedSnapshotState {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            entry_count: snapshot.entries.len(),
            active_leaf: snapshot.active_leaf,
        });
    }

    #[cfg(test)]
    fn load_count(&self) -> usize {
        self.loads.load(Ordering::Relaxed)
    }

    fn append(
        &self,
        read_snapshot: &Arc<Mutex<vanora_session::SessionSnapshot>>,
        kind: impl Into<String>,
        data: Value,
        persist_now: bool,
    ) -> Result<vanora_session::SessionEntry> {
        if self.is_persisted() {
            let AppendedSessionEntry { entry, index } =
                self.store.append_with_index(self.id, kind, data)?;
            let mut local = read_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // The store just wrote at `index`, so a copy with exactly that many
            // entries only needs the appended entry instead of a full reload.
            let in_sync = local.entries.len() == index;
            if in_sync {
                local.entries.push(entry.clone());
                local.active_leaf = Some(entry.id);
            }
            drop(local);
            if in_sync {
                self.remember_appended(read_snapshot);
            } else {
                *read_snapshot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    self.store.load(self.id)?;
                *self
                    .appended
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            }
            return Ok(entry);
        }

        let mut snapshot = read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = push_session_entry(&mut snapshot, kind, data);
        if persist_now {
            if let Err(error) = self.store.create_snapshot(&snapshot) {
                snapshot.entries.pop();
                snapshot.active_leaf = entry.parent_id;
                return Err(error.into());
            }
            self.persisted.store(true, Ordering::Release);
            drop(snapshot);
            self.remember_appended(read_snapshot);
        }
        Ok(entry)
    }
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
    append_session_entry_with_trigger(
        persistence,
        read_snapshot,
        "message",
        serde_json::to_value(message)?,
        message.starts_conversation(),
    )
}

fn append_session_entry(
    persistence: Option<&Persistence>,
    read_snapshot: &Arc<Mutex<vanora_session::SessionSnapshot>>,
    kind: impl Into<String>,
    data: Value,
) -> Result<vanora_session::SessionEntry> {
    append_session_entry_with_trigger(persistence, read_snapshot, kind, data, false)
}

fn append_session_entry_with_trigger(
    persistence: Option<&Persistence>,
    read_snapshot: &Arc<Mutex<vanora_session::SessionSnapshot>>,
    kind: impl Into<String>,
    data: Value,
    persist_now: bool,
) -> Result<vanora_session::SessionEntry> {
    if let Some(persistence) = persistence {
        return persistence.append(read_snapshot, kind, data, persist_now);
    }

    let mut snapshot = read_snapshot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Ok(push_session_entry(&mut snapshot, kind, data))
}

fn push_session_entry(
    snapshot: &mut vanora_session::SessionSnapshot,
    kind: impl Into<String>,
    data: Value,
) -> vanora_session::SessionEntry {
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
    entry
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
        let snapshot = persistence.snapshot(read_snapshot)?;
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
        // The model-facing text stays the synthetic user message; the TUI replays this block
        // instead of painting a user band when the session is restored.
        object.insert(
            RPC_BASH_DATA_FIELD.to_owned(),
            serde_json::json!({
                "command": completed.command,
                "output": completed.result.output,
                "exitCode": completed.result.exit_code,
                "cancelled": completed.result.cancelled,
                "truncated": completed.result.truncated,
                "fullOutputPath": completed.result.full_output_path,
                "excludeFromContext": completed.exclude_from_context,
            }),
        );
    }
    let message_entry =
        append_session_entry_with_trigger(persistence, read_snapshot, "message", entry_data, true)?;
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
    let mut goal: GoalState = goal;
    goal.mark_persisted();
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

pub(crate) fn legacy_permission_preset(mode: PermissionMode) -> PermissionPreset {
    match mode {
        PermissionMode::Allow => PermissionPreset::FullAccess,
        PermissionMode::Ask => PermissionPreset::AskForApproval,
        PermissionMode::ReadOnly => PermissionPreset::ReadOnly,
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

/// Composes the prompt a turn actually sends: the session prompt, plan mode,
/// and the permissions in force right now.
///
/// The permissions block is rebuilt every turn because `sandbox_active` can
/// change between turns; a stale block would tell the model it is confined
/// after the sandbox has gone away, which is worse than saying nothing.
pub(crate) fn active_system_prompt(
    base: &str,
    permissions: &crate::permissions::SessionPermissions,
) -> String {
    let with_plan = plan_system_prompt(base, permissions.plan.is_active());
    let boundary = session_boundary(permissions);
    // The renderer keys confinement off `sandbox_active`, so a session whose
    // sandbox exists but is bypassed must report it as inactive here rather
    // than leaving two sources of truth to disagree.
    let sandbox_active = boundary == crate::permissions::Boundary::InsideSandbox;
    let context = permissions
        .context(boundary)
        .with_sandbox_active(sandbox_active);
    format!(
        "{with_plan}\n\n<permissions instructions>\n{}\n</permissions instructions>",
        crate::permissions::render_permissions_instructions(&context).trim_end()
    )
}

/// The boundary a foreground turn's shell commands will actually run under.
///
/// `build_command_executor` returns the local executor, with no sandbox, when
/// the mode is full access or the sandbox never came up; plan mode narrows the
/// preset to read-only first, so it keeps a sandbox.
fn session_boundary(
    permissions: &crate::permissions::SessionPermissions,
) -> crate::permissions::Boundary {
    use crate::permissions::{Boundary, SandboxMode};
    let sandboxed = permissions.effective_sandbox_mode() != SandboxMode::DangerFullAccess;
    if sandboxed && permissions.sandbox_active {
        Boundary::InsideSandbox
    } else {
        Boundary::SandboxUnavailable
    }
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

/// Replace a command executor so it matches the session's effective sandbox.
///
/// Existing processes are terminated before the executor is swapped, and the
/// returned mode records what the new executor was built for.
fn rebuild_command_executor_for_session(
    tool_dir: &Path,
    command_executor: &mut Arc<dyn ToolCommandExecutor>,
    permission: &mut SessionPermissions,
) -> SandboxMode {
    let sandbox_mode = permission.effective_sandbox_mode();
    // A permission change updates the executor's mode in place, so commands already
    // running keep the confinement they started with instead of being killed.
    if command_executor.set_sandbox_mode(sandbox_mode) {
        return sandbox_mode;
    }
    let mut sandbox_active = false;
    let executor = build_command_executor(tool_dir, sandbox_mode, &mut sandbox_active);
    command_executor.reset_sessions();
    *command_executor = executor;
    permission.sandbox_active = sandbox_active;
    sandbox_mode
}

fn plugin_event_name(event: &AgentEvent) -> Option<plugins::PluginEventName> {
    use plugins::PluginEventName as Event;
    Some(match event {
        AgentEvent::AgentStart => Event::AgentStart,
        AgentEvent::AgentEnd => Event::AgentEnd,
        AgentEvent::AgentSettled { .. } => Event::AgentSettled,
        AgentEvent::TurnStart { .. } => Event::TurnStart,
        AgentEvent::TurnEnd { .. } => Event::TurnEnd,
        AgentEvent::MessageStart { .. } => Event::MessageStart,
        AgentEvent::TextDelta { .. } => Event::MessageUpdate,
        AgentEvent::MessageEnd { .. } => Event::MessageEnd,
        AgentEvent::ToolCallStart { .. } => Event::ToolExecutionStart,
        AgentEvent::ToolCallOutput { .. } => Event::ToolExecutionUpdate,
        AgentEvent::ToolCallEnd { .. } => Event::ToolExecutionEnd,
        _ => return None,
    })
}

/// Build the notification only when a plugin subscribed to its event.
fn subscribed_plugin_notification(
    plugins: &plugins::PluginManager,
    event: &AgentEvent,
) -> Option<(plugins::PluginEventName, Value)> {
    if !plugins.subscribes(plugin_event_name(event)?) {
        return None;
    }
    plugin_notification(event)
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
        let permission_preset = match config.permission_preset {
            Some(preset) => preset,
            None => legacy_permission_preset(config.permission_mode),
        };
        let permission_rules = PermissionRules::load_project(&tool_dir)?;
        let mut sandbox_active = false;
        let command_executor = build_command_executor(
            &tool_dir,
            permission_preset.sandbox_mode(),
            &mut sandbox_active,
        );
        let permission = SessionPermissions {
            preset: permission_preset,
            plan: PlanState::new(),
            rules: permission_rules,
            sandbox_active,
        };
        let access = permission.file_access();
        tool_workspace.set_file_access(access.read_outside, access.write_outside);
        let legacy_permission_mode = crate::tools::permission_mode_for(&permission);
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
            command_executor_sandbox_mode: permission_preset.sandbox_mode(),
            messages: Vec::new(),
            context_usage_cache: Mutex::new(None),
            #[cfg(test)]
            context_usage_computations: AtomicUsize::new(0),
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
            auto_resize_images: Arc::new(AtomicBool::new(config.auto_resize_images)),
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
        self.invalidate_context_usage();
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
        let image_resize = self.image_resize_options().cloned();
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
            image_resize,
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

    /// Whether images are resized to the active model's configured limits.
    pub fn auto_resize_images(&self) -> bool {
        self.auto_resize_images.load(Ordering::Relaxed)
    }

    /// Enable or disable model-specific image resizing for this session. The
    /// switch is runtime-only; frontends persist their own preference.
    pub fn set_auto_resize_images(&self, enabled: bool) {
        self.auto_resize_images.store(enabled, Ordering::Relaxed);
    }

    fn image_resize_options(&self) -> Option<&crate::ModelImageResizeOptions> {
        if self.auto_resize_images() {
            self.provider.model_image_resize()
        } else {
            None
        }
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

    /// Select the transport for subsequent provider requests.
    ///
    /// The choice applies to the next request; an active turn keeps the
    /// transport it started with.
    pub fn set_preferred_transport(&mut self, transport: PreferredTransport) {
        self.request_options.transport = Some(transport);
    }

    /// Enable or disable Vanora's install-telemetry attribution for subsequent
    /// provider requests.
    ///
    /// Enabling attributes a request identity without attribution; disabling
    /// removes only Vanora's attribution, so a caller-supplied one stays. An
    /// active turn keeps the identity it started with.
    pub fn set_install_telemetry(&mut self, enabled: bool) {
        crate::provider::request::apply_install_telemetry_attribution(
            &mut self.request_options.identity,
            enabled,
        );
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
        let tools_revision = self.tools_revision();
        let mut cache = self
            .context_usage_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = cache.as_ref()
            && cached.context_window == context_window
            && cached.tools_revision == tools_revision
            && cached.messages_len == self.messages.len()
            && cached.identity.0 == identity.0
            && cached.identity.1 == identity.1
            && cached.identity.2 == identity.2
            && excluded_matches(&cached.excluded, &self.retry_excluded_messages)
        {
            return Some(cached.value.clone());
        }
        #[cfg(test)]
        self.context_usage_computations
            .fetch_add(1, Ordering::Relaxed);
        let context =
            agent::context_projection(&self.messages, identity, &self.retry_excluded_messages);
        let same_tools = cache.as_ref().is_some_and(|cached| {
            cached.tools_revision == tools_revision
                && cached.identity.0 == identity.0
                && cached.identity.1 == identity.1
                && cached.identity.2 == identity.2
        });
        let tool_specs = if same_tools {
            cache
                .as_ref()
                .map(|cached| cached.tool_specs.clone())
                .unwrap_or_default()
        } else {
            agent::current_model_tool_specs(
                &context,
                &self.mcp,
                Some(self.plugins.as_ref()),
                None,
                self.subagent_config.codemode_mode,
                self.subagent_config.codemode_inline_budget,
            )
            .ok()?
        };
        let tokens = provider::estimate::estimate_context_tokens(
            &context,
            &self.system_prompt_with_skills(),
            &tool_specs,
        );
        let percent = tokens as f64 / context_window as f64 * 100.0;
        let value = serde_json::json!({
            "tokens": tokens,
            "contextWindow": context_window,
            "percent": percent,
        });
        let mut excluded = self
            .retry_excluded_messages
            .iter()
            .copied()
            .collect::<Vec<_>>();
        excluded.sort_unstable();
        *cache = Some(ContextUsageCache {
            identity: (
                identity.0.to_owned(),
                identity.1.to_owned(),
                identity.2.to_owned(),
            ),
            context_window,
            tools_revision,
            messages_len: self.messages.len(),
            excluded,
            tool_specs,
            value: value.clone(),
        });
        Some(value)
    }

    fn tools_revision(&self) -> ToolsRevision {
        let allowed_tools = self
            .session_allowed_tools
            .iter()
            .fold(0_u64, |combined, name| {
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                name.hash(&mut hasher);
                combined ^ hasher.finish()
            });
        ToolsRevision {
            mcp_definitions: self.mcp.definitions().len(),
            mcp_deferred: self.mcp.has_deferred_tools(),
            plugin_tools: self.plugins.tools().count(),
            allowed_tools,
            codemode_mode: self.subagent_config.codemode_mode,
            codemode_inline_budget: self.subagent_config.codemode_inline_budget,
        }
    }

    fn invalidate_context_usage(&self) {
        *self
            .context_usage_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    #[cfg(test)]
    fn context_usage_computation_count(&self) -> usize {
        self.context_usage_computations.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn persist_pending_for_test(&self) -> Result<()> {
        let Some(persistence) = &self.persistence else {
            return Ok(());
        };
        if persistence.is_persisted() {
            return Ok(());
        }
        let snapshot = self
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        persistence.store.create_snapshot(&snapshot)?;
        persistence.persisted.store(true, Ordering::Release);
        Ok(())
    }

    /// Session statistics with the current context estimate attached.
    pub fn session_stats(&self) -> SessionStatsSnapshot {
        let (snapshot, session_id) = match &self.persistence {
            Some(persistence) => (
                persistence
                    .snapshot(&self.read_snapshot)
                    .unwrap_or_else(|_| {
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
        if let Some(id) = reserved_id {
            // A caller that reserves an id (the server's create-session RPC)
            // expects the file to be addressable immediately.
            let initial_entry = thinking_selection_entry(session.thinking_selection)
                .map(|data| ("thinking_level_change".to_owned(), data));
            let snapshot = store.create_with_id(id, metadata, initial_entry)?;
            *session
                .read_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = snapshot;
            session.persistence = Some(Persistence::existing(store, id));
        } else {
            let id = SessionId::new();
            {
                let mut snapshot = session
                    .read_snapshot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                snapshot.id = id;
                snapshot.metadata = metadata;
            }
            session.persistence = Some(Persistence::pending(store, id));
        }
        session.sync_session_name_state(None);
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

        let mut session = Self::new(config.with_session_defaults(settings))?;
        let selection_changed = requested_selection != ThinkingSelection::Unspecified
            && session.thinking_selection() != persisted_selection;
        session.messages = messages;
        session.retry_excluded_messages = retry_excluded_messages;
        session.goal = goal;
        session.todos = todos;
        session.permission.plan = plan;
        if session.permission.plan.is_active() {
            session.permission.preset = PermissionPreset::ReadOnly;
        }
        session.permission_mode = crate::tools::permission_mode_for(&session.permission);
        session.sync_command_executor();
        session.codemode_store = codemode_store;
        *session
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = snapshot;
        session.persistence = Some(Persistence::existing(store, id));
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
        let snapshot = empty_session_snapshot(metadata);
        let new_persistence = self
            .persistence
            .as_ref()
            .map(|persistence| Persistence::pending(persistence.store.clone(), snapshot.id));

        self.background_subagents.cancel_all();
        self.command_executor.reset_sessions();
        self.queue.clear_queue();
        self.messages.clear();
        self.retry_excluded_messages.clear();
        self.goal = GoalState::default();
        self.todos = TodoState::default();
        let mut preset = self.permission.preset;
        self.permission.plan.deactivate(&mut preset);
        self.permission.preset = preset;
        self.permission.plan = PlanState::default();
        self.permission_mode = crate::tools::permission_mode_for(&self.permission);
        self.sync_command_executor();
        self.codemode_store.clear();
        self.session_allowed_tools.clear();
        self.invalidate_context_usage();
        *self
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = snapshot;
        self.persistence = new_persistence;
        self.sync_session_name_state(None);
        self.persist_current_thinking_selection()?;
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
        let (store, source_id, persisted) = self
            .persistence
            .as_ref()
            .map(|persistence| {
                (
                    persistence.store.clone(),
                    persistence.id,
                    persistence.is_persisted(),
                )
            })
            .ok_or_else(|| anyhow::anyhow!("fork requires a persistent session"))?;
        if !persisted {
            anyhow::bail!("fork requires a session with a saved message");
        }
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
            self.permission.preset = PermissionPreset::ReadOnly;
        }
        self.permission_mode = crate::tools::permission_mode_for(&self.permission);
        self.sync_command_executor();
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
        self.invalidate_context_usage();
        let persistence = self
            .persistence
            .as_mut()
            .expect("persistent session checked above");
        persistence.id = branch.id;
        *persistence
            .appended
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;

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
            Some(persistence) => persistence.snapshot(&self.read_snapshot),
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
        if let Some(persistence) = &self.persistence
            && persistence.is_persisted()
        {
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
        if let Some(persistence) = &self.persistence
            && persistence.is_persisted()
        {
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
        self.invalidate_context_usage();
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
            Some(persistence) => persistence.snapshot(&self.read_snapshot)?,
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
        if let Some(persistence) = &self.persistence
            && persistence.is_persisted()
        {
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
            .filter(|persistence| persistence.is_persisted())
            .map(|persistence| SessionReadSource::Persistent {
                store: persistence.store.clone(),
                id: persistence.id,
            })
            .unwrap_or_else(|| SessionReadSource::Memory {
                snapshot: Arc::clone(&self.read_snapshot),
                id: self.persistence.as_ref().map(|persistence| persistence.id),
            });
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
        let decision = decide(&permission_call, &self.permission.context(boundary));
        let denied = (decision.action != DecisionAction::Allow).then(|| {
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
        self.command_executor_sandbox_mode = self.permission.effective_sandbox_mode();
    }

    /// Rebuild the command executor for the session's effective sandbox mode.
    fn rebuild_command_executor(&mut self) {
        self.command_executor_sandbox_mode = rebuild_command_executor_for_session(
            &self.tool_dir,
            &mut self.command_executor,
            &mut self.permission,
        );
    }

    /// Rebuild the executor only when the effective sandbox mode changed.
    fn sync_command_executor(&mut self) {
        if self.command_executor_sandbox_mode != self.permission.effective_sandbox_mode() {
            self.rebuild_command_executor();
        }
        let access = self.permission.file_access();
        self.tool_workspace
            .set_file_access(access.read_outside, access.write_outside);
    }

    /// Return the current plan-mode state.
    pub fn plan_state(&self) -> &PlanState {
        &self.permission.plan
    }

    /// Return the current permission preset.
    pub fn permission_preset(&self) -> PermissionPreset {
        self.permission.preset
    }

    /// Apply a frontend-requested permission preset change.
    pub fn set_permission_preset(&mut self, preset: PermissionPreset) {
        self.permission.preset = preset;
        self.permission_mode = crate::tools::permission_mode_for(&self.permission);
        self.sync_command_executor();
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
        let previous_preset = self.permission.preset;
        let previous_mode = self.permission_mode;
        let changed = match action {
            "on" | "enter" | "start" => {
                if !self.permission.plan.is_active() {
                    self.permission.plan.activate(&mut self.permission.preset);
                }
                if let Some(plan) = plan_text {
                    self.permission.plan.set_plan(plan);
                }
                true
            }
            "off" | "exit" | "stop" => {
                if self.permission.plan.is_active() {
                    self.permission.plan.deactivate(&mut self.permission.preset);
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
        self.permission_mode = crate::tools::permission_mode_for(&self.permission);
        if changed
            && let Err(error) = append_session_entry(
                self.persistence.as_ref(),
                &self.read_snapshot,
                "plan_state",
                serde_json::to_value(&self.permission.plan)?,
            )
        {
            self.permission.plan = previous_plan;
            self.permission.preset = previous_preset;
            self.permission_mode = previous_mode;
            self.sync_command_executor();
            return Err(error.context("could not persist plan state"));
        }
        self.sync_command_executor();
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
        if self.persistence.is_none() {
            anyhow::bail!(
                "goal actions require a persisted session; start without --no-session to set a goal"
            );
        }
        self.goal.policy = GoalPolicy {
            persisted: true,
            token_budget_cap: self
                .settings
                .as_ref()
                .and_then(|settings| settings.max_goal_token_budget),
        };
        let token_budget_cap = self.goal.policy.token_budget_cap;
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
            "set" => self.goal.execute(&input)?,
            "edit" => {
                let objective = input
                    .get("title")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|title| !title.is_empty())
                    .map(str::to_owned);
                if let Some(objective) = objective.as_deref() {
                    crate::goal::validate_goal_title(objective)?;
                }
                let token_budget = match input.get("token_budget") {
                    None => None,
                    Some(serde_json::Value::Null) => Some(None),
                    Some(value) => match value.as_u64().filter(|budget| *budget > 0) {
                        Some(budget) => {
                            if let Some(cap) = token_budget_cap
                                && budget > cap
                            {
                                anyhow::bail!(
                                    "goal token budget {budget} exceeds the configured maximum of {cap}"
                                );
                            }
                            Some(Some(budget))
                        }
                        None => anyhow::bail!("goal token budget must be a positive integer"),
                    },
                };
                let turn_limit = match input.get("automatic_turn_limit") {
                    None => None,
                    Some(serde_json::Value::Null) => Some(None),
                    Some(value) => match value.as_u64().and_then(|limit| u32::try_from(limit).ok())
                    {
                        Some(limit) if limit > 0 => Some(Some(limit)),
                        _ => anyhow::bail!("goal turn limit must be a positive integer"),
                    },
                };
                if objective.is_none() && token_budget.is_none() && turn_limit.is_none() {
                    anyhow::bail!(
                        "goal edit requires an objective, a token budget, or an automatic turn limit"
                    );
                }
                let goal = self
                    .goal
                    .goal
                    .as_mut()
                    .ok_or_else(|| anyhow::anyhow!("cannot edit: no current goal"))?;
                let mut changes = Vec::new();
                if let Some(objective) = objective {
                    goal.title = objective.clone();
                    changes.push(format!("objective updated: {objective}"));
                }
                if let Some(budget) = token_budget {
                    goal.token_budget = budget;
                    changes.push(match budget {
                        Some(budget) => format!("token budget set to {budget}"),
                        None => "token budget cleared".to_owned(),
                    });
                }
                if let Some(limit) = turn_limit {
                    goal.automatic_turn_limit = limit;
                    changes.push(match limit {
                        Some(limit) => format!("automatic turn limit set to {limit}"),
                        None => "automatic turn limit cleared".to_owned(),
                    });
                }
                format!("Goal #{} {}", goal.id, changes.join("; "))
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
        if self.goal != previous {
            self.goal.mark_persisted();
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
        self.queue.set_prompt_templates(templates);
    }

    /// Configure the skill commands and catalog used by the headless agent.
    pub fn set_skill_catalog(&mut self, skills: Arc<SkillCatalog>) {
        self.tool_workspace.set_skill_catalog(Arc::clone(&skills));
        self.queue.set_skill_catalog(skills);
        self.invalidate_context_usage();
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
        self.invalidate_context_usage();
        Ok(true)
    }

    /// Submit one prompt while retaining prior turns in this conversation.
    pub async fn prompt<F>(&mut self, prompt: String, sink: &mut F) -> Result<()>
    where
        F: FnMut(AgentEvent) -> Result<()> + Send,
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
        F: FnMut(AgentEvent) -> Result<()> + Send,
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
        F: FnMut(AgentEvent) -> Result<()> + Send,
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
        F: FnMut(AgentEvent) -> Result<()> + Send,
    {
        self.prompt(prompt, sink).await?;
        Ok(PromptDisposition::Started)
    }

    /// Start one automatic goal turn when an active goal exists.
    ///
    /// The turn input is a hidden developer message, matching the continuation
    /// the runtime starts at an idle boundary, so it never becomes a user turn.
    /// Returns whether a turn ran.
    pub async fn continue_goal<F>(
        &mut self,
        cancellation: &CancellationToken,
        sink: &mut F,
    ) -> Result<bool>
    where
        F: FnMut(AgentEvent) -> Result<()> + Send,
    {
        if self.permission.plan.is_active() {
            return Ok(false);
        }
        let Some(text) = self.goal.active().map(crate::goal::continuation_prompt) else {
            return Ok(false);
        };
        let _run = self
            .queue
            .start(QueueRunState::Prompt, cancellation.clone())?;
        self.run_prepared_prompt(
            text,
            Vec::new(),
            model::UserInputKind::Developer,
            cancellation,
            sink,
        )
        .await?;
        Ok(true)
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
        F: FnMut(AgentEvent) -> Result<()> + Send,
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
        F: FnMut(AgentEvent) -> Result<()> + Send,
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
        self.run_prepared_prompt(
            prompt,
            images,
            model::UserInputKind::User,
            cancellation,
            sink,
        )
        .await
    }

    async fn run_prepared_prompt<F>(
        &mut self,
        prompt: String,
        images: Vec<ImageContent>,
        kind: model::UserInputKind,
        cancellation: &CancellationToken,
        sink: &mut F,
    ) -> Result<()>
    where
        // The agent loop takes its sink as a `Send` trait object so it compiles
        // once and its future stays `Send` for spawned sessions.
        F: FnMut(AgentEvent) -> Result<()> + Send,
    {
        // Model goal actions may create state the session cannot persist (an
        // ephemeral --no-session run) or exceed a configured budget cap.
        self.goal.policy = GoalPolicy {
            persisted: self.persistence.is_some(),
            token_budget_cap: self
                .settings
                .as_ref()
                .and_then(|settings| settings.max_goal_token_budget),
        };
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
        let auto_resize_images = Arc::clone(&self.auto_resize_images);
        let sink_failed = AtomicBool::new(false);
        let pass_turns = AtomicUsize::new(0);
        let pass_trailing_empty = AtomicUsize::new(0);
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
            if let Some((name, payload)) =
                subscribed_plugin_notification(notification_plugins.as_ref(), &event)
            {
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
                AgentEvent::TurnEnd {
                    turn, tool_results, ..
                } => {
                    current_turn.store((*turn).saturating_add(1), Ordering::Relaxed);
                    turn_finished.store(true, Ordering::Relaxed);
                    pass_turns.fetch_add(1, Ordering::Relaxed);
                    // A turn counts as activity only when a tool result
                    // succeeded; denied, failed, or absent tool calls leave the
                    // goal audit empty.
                    if turn_had_tool_activity(tool_results) {
                        pass_trailing_empty.store(0, Ordering::Relaxed);
                    } else {
                        pass_trailing_empty.fetch_add(1, Ordering::Relaxed);
                    }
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
                command_executor_sandbox_mode,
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
                kind,
            });
            let mut start_turn = 1;
            let mut start_with_follow_up = false;
            // The empty-turn guard counts only runtime-started turns.
            let mut automatic_pass = false;
            loop {
                pass_turns.store(0, Ordering::Relaxed);
                pass_trailing_empty.store(0, Ordering::Relaxed);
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
                let mut active_system_prompt = active_system_prompt(&system_prompt, permission);
                if let Some(current) = goal.active() {
                    active_system_prompt.push_str("\n\n");
                    active_system_prompt.push_str(&crate::goal::goal_context(current));
                }
                // Borrow the provider only for this foreground turn. A model or
                // thinking switch can replace `provider` and `request_options`
                // before the next turn, so the reviewer is rebuilt each pass.
                let reviewer = crate::auto_review::ProviderAutoReviewer::new(
                    provider,
                    request_options,
                );
                let outcome = agent::run_prompt_with_queue(
                    agent::PromptRunContext {
                        provider,
                        messages,
                        tool_dir,
                        tool_workspace,
                        command_executor,
                        permissions: permission,
                        reviewer: Some(&reviewer),
                        tool_execution_mode: *tool_execution_mode,
                        interaction: interaction.as_ref(),
                        session_allowed_tools,
                        mcp,
                        plugins: Some(self.plugins.as_ref()),
                        session_id: &session_id,
                        plugin_actions: Some(&plugin_actions),
                        goal,
                        todos,
                        subagent_config,
                        background_subagents: Some(&*background_subagents),
                        mid_convo_state: &mut self.mid_convo_state,
                        prompt: next_prompt.take(),
                        cancellation,
                        system_prompt: &active_system_prompt,
                        allowed_tools: None,
                        codemode_store,
                        queue: Some(&queue),
                        request_options,
                        auto_resize_images: Some(auto_resize_images.as_ref()),
                        auto_compaction_enabled: *auto_compaction_enabled,
                        compaction_settings,
                        compaction_active: compaction_active.as_ref(),
                        auto_retry_enabled: *auto_retry_enabled,
                        retry_policy,
                        retry_control: &retry_control,
                        retry_excluded_messages,
                        message_entry_ids: Some(&session_message_entry_ids),
                        start_turn,
                        start_with_follow_up,
                        pending_switch: Some(pending_switch),
                    },
                    agent::PromptRunCallbacks {
                        persist: &mut persist,
                        persist_goal: &mut persist_goal,
                        persist_todos: &mut persist_todos,
                        persist_plan: &mut persist_plan,
                        persist_codemode_store: &mut persist_codemode_store,
                        persist_retry_exclusion: &mut persist_retry_exclusion,
                        sink: &mut tracked_sink,
                    },
                )
                .await?;
                if *command_executor_sandbox_mode != permission.effective_sandbox_mode() {
                    *command_executor_sandbox_mode = rebuild_command_executor_for_session(
                        tool_dir.as_path(),
                        command_executor,
                        permission,
                    );
                }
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
                    // An interrupted goal stops where it is; the user resumes it
                    // explicitly instead of the runtime continuing silently.
                    if goal.active().is_some() && goal.pause().is_ok() {
                        persist_goal(goal)?;
                        goal.mark_persisted();
                        tracked_sink(AgentEvent::GoalTodoStateChanged {
                            goal: goal.clone(),
                            todos: todos.clone(),
                        })?;
                    }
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
                if goal.active().is_some()
                    && !sink_failed.load(Ordering::Relaxed)
                    && !permission.plan.is_active()
                {
                    let turns = pass_turns.swap(0, Ordering::Relaxed) as u32;
                    let trailing_empty =
                        pass_trailing_empty.swap(0, Ordering::Relaxed) as u32;
                    // Usage is already current from per-response tokens and
                    // per-tool seconds; this pass only advances the audits.
                    let blocked = turns > 0
                        && goal.note_goal_pass(
                            if automatic_pass { turns } else { 0 },
                            turns,
                            trailing_empty,
                        );
                    if goal.persistence_due() {
                        persist_goal(goal)?;
                        goal.mark_persisted();
                    }
                    tracked_sink(AgentEvent::GoalTodoStateChanged {
                        goal: goal.clone(),
                        todos: todos.clone(),
                    })?;
                    // A queued user prompt always wins over automatic work.
                    if !blocked
                        && !queue.has_pending()
                        && let Some(current) = goal.active()
                    {
                        let text = crate::goal::continuation_prompt(current);
                        next_prompt = Some(model::UserInput::developer(text));
                        automatic_pass = true;
                        tracked_sink(AgentEvent::AgentStart)?;
                        continue;
                    }
                }
                if queue.settle_if_empty() {
                    return Ok(false);
                }

                if !queue.has_pending() && queue.settle_if_empty() {
                    return Ok(false);
                }

                // Input queued by an `agent_end` observer starts one more pass
                // against the same transcript before the session settles.
                automatic_pass = false;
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
                // A cancelled pass pauses the goal even when the failure text
                // also resembles a provider usage limit.
                let usage_limited = !cancellation.is_cancelled()
                    && crate::agent::is_permanent_provider_limit_error(&message);
                if self
                    .goal
                    .note_failed_pass(cancellation.is_cancelled(), usage_limited)
                {
                    let persisted = serde_json::to_value(&self.goal).is_ok_and(|data| {
                        append_session_entry(
                            self.persistence.as_ref(),
                            &self.read_snapshot,
                            "goal_state",
                            data,
                        )
                        .is_ok()
                    });
                    if persisted {
                        self.goal.mark_persisted();
                    }
                    if persisted && !sink_failed.load(Ordering::Relaxed) {
                        let _ = tracked_sink(AgentEvent::GoalTodoStateChanged {
                            goal: self.goal.clone(),
                            todos: self.todos.clone(),
                        });
                    }
                }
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
        F: FnMut(AgentEvent) -> Result<()> + Send,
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
        let image_resize = self.image_resize_options().cloned();
        let images = normalize_raw_images_for_model(images, image_resize).await?;
        self.queue.start_prepared_prompt();
        self.run_prepared_prompt(
            prompt,
            images,
            model::UserInputKind::User,
            cancellation,
            sink,
        )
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
    F: FnMut(AgentEvent) -> Result<()> + Send,
{
    AgentSession::new(config)?.prompt(prompt, sink).await
}

#[cfg(test)]
mod session_tree_tests {
    use super::*;
    use crate::session_read::build_session_tree;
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

    #[test]
    fn unsubscribed_events_skip_notification_payloads() {
        let plugins = plugins::PluginManager::empty();
        assert!(!plugins.subscribes(plugins::PluginEventName::MessageUpdate));

        let delta = AgentEvent::TextDelta {
            text: "streamed".to_owned(),
        };
        assert_eq!(subscribed_plugin_notification(&plugins, &delta), None);
        // Callers that do have a subscriber still receive the mapped payload.
        assert!(plugin_notification(&delta).is_some());
    }
}

#[cfg(test)]
mod session_initialization_tests {
    use super::*;
    use crate::session_read::session_fork_messages;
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
            auto_resize_images: true,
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
    fn ephemeral_sessions_reject_goal_actions() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = AgentSession::new(run_config(directory.path())).unwrap();
        let error = session
            .apply_goal_action(&json!({"action": "set", "objective": "Ephemeral work"}))
            .expect_err("an ephemeral session cannot persist a goal");
        assert!(error.to_string().contains("persisted session"), "{error:#}");
        assert!(session.goal_state().current().is_none());
    }

    #[test]
    fn configured_goal_budget_cap_limits_frontend_edits() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path().join("data"));
        let mut session = AgentSession::create(run_config(directory.path()), store).unwrap();
        session.set_settings(Arc::new(VanoraSettings {
            max_goal_token_budget: Some(5000),
            ..VanoraSettings::default()
        }));
        let error = session
            .apply_goal_action(&json!({
                "action": "set",
                "objective": "Too expensive",
                "token_budget": 5001
            }))
            .expect_err("budget above the configured cap must be rejected");
        assert!(
            error.to_string().contains("configured maximum of 5000"),
            "{error:#}"
        );
        session
            .apply_goal_action(&json!({
                "action": "set",
                "objective": "At the cap",
                "token_budget": 5000
            }))
            .expect("budget at the configured cap is accepted");
        let error = session
            .apply_goal_action(&json!({"action": "edit", "token_budget": 5001}))
            .expect_err("edit above the configured cap must be rejected");
        assert!(
            error.to_string().contains("configured maximum of 5000"),
            "{error:#}"
        );
    }

    #[test]
    fn image_auto_resize_defaults_on_and_can_be_toggled() {
        let directory = tempfile::tempdir().unwrap();
        let session = AgentSession::new(run_config(directory.path())).unwrap();
        assert!(session.auto_resize_images());

        session.set_auto_resize_images(false);
        assert!(!session.auto_resize_images());

        session.set_auto_resize_images(true);
        assert!(session.auto_resize_images());
    }

    #[test]
    fn context_usage_reuses_the_estimate_until_messages_change() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = AgentSession::new(run_config(directory.path())).unwrap();

        let first = session
            .context_usage()
            .expect("the model has a context window");
        assert_eq!(session.context_usage_computation_count(), 1);
        assert_eq!(session.context_usage(), Some(first.clone()));
        assert_eq!(session.context_usage_computation_count(), 1);

        session.messages.push(model::Message::UserAt {
            text: "a message after the cached estimate".to_owned(),
            timestamp: 1,
        });
        let updated = session.context_usage().expect("usage after the message");
        assert_eq!(session.context_usage_computation_count(), 2);
        assert_ne!(updated["tokens"], first["tokens"]);
        assert_eq!(session.context_usage(), Some(updated));
        assert_eq!(session.context_usage_computation_count(), 2);
    }

    #[tokio::test]
    async fn full_access_sessions_read_outside_the_workspace() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        let outside = directory.path().join("outside.txt");
        std::fs::write(&outside, "outside").unwrap();
        let outside = outside.to_string_lossy().into_owned();

        let mut config = run_config(&root);
        config.permission_preset = Some(PermissionPreset::FullAccess);
        let full = AgentSession::new(config).unwrap();
        assert!(full.tool_workspace.resolve_for_read(&outside).await.is_ok());

        let mut confined_config = run_config(&root);
        confined_config.permission_preset = Some(PermissionPreset::AskForApproval);
        let confined = AgentSession::new(confined_config).unwrap();
        assert!(
            confined
                .tool_workspace
                .resolve_for_read(&outside)
                .await
                .is_err()
        );
    }

    #[test]
    fn run_config_disables_image_auto_resize_at_construction() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = run_config(directory.path());
        config.auto_resize_images = false;

        let session = AgentSession::new(config).unwrap();
        assert!(!session.auto_resize_images());
    }

    #[test]
    fn set_preferred_transport_applies_to_later_requests() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = AgentSession::new(run_config(directory.path())).unwrap();
        assert_eq!(session.request_options.transport, None);

        session.set_preferred_transport(PreferredTransport::WebsocketCached);

        assert_eq!(
            session.request_options.transport,
            Some(PreferredTransport::WebsocketCached)
        );
    }

    #[test]
    fn set_install_telemetry_updates_the_request_attribution() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = AgentSession::new(run_config(directory.path())).unwrap();
        assert!(session.request_options.identity.is_none());

        session.set_install_telemetry(true);
        assert_eq!(
            session
                .request_options
                .identity
                .as_ref()
                .and_then(|identity| identity.attribution.clone()),
            Some(crate::provider::request::vanora_client_attribution())
        );

        session.set_install_telemetry(false);
        assert_eq!(
            session
                .request_options
                .identity
                .as_ref()
                .and_then(|identity| identity.attribution.as_ref()),
            None
        );

        let explicit = ClientAttribution {
            name: "acme".to_owned(),
            url: "https://acme.test".to_owned(),
            categories: None,
        };
        session.request_options.identity = Some(ClientIdentity {
            attribution: Some(explicit.clone()),
            ..ClientIdentity::default()
        });
        session.set_install_telemetry(false);
        assert_eq!(
            session.request_options.identity,
            Some(ClientIdentity {
                attribution: Some(explicit),
                ..ClientIdentity::default()
            })
        );
    }

    #[test]
    fn new_session_defers_its_file_until_the_first_user_message() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let session = AgentSession::create(run_config(directory.path()), store.clone()).unwrap();
        let id = session.session_id().unwrap();

        assert!(!store.session_path(id).exists());
        assert!(
            session
                .session_read_handle()
                .unwrap()
                .session_file()
                .is_none()
        );
        assert_eq!(session.session_stats().user_messages, 0);

        let message = model::Message::UserAt {
            text: "first prompt".to_owned(),
            timestamp: 1,
        };
        let entry = append_session_entry_with_trigger(
            session.persistence.as_ref(),
            &session.read_snapshot,
            "message",
            serde_json::to_value(&message).unwrap(),
            true,
        )
        .unwrap();

        assert!(store.session_path(id).exists());
        let snapshot = store.load(id).unwrap();
        assert_eq!(snapshot.entries.len(), 1);
        assert_eq!(snapshot.entries[0].id, entry.id);
        assert_eq!(snapshot.entries[0].kind, "message");
        assert_eq!(
            session
                .session_read_handle()
                .unwrap()
                .session_file()
                .as_deref(),
            Some(store.session_path(id).as_path())
        );
    }

    #[test]
    fn frontend_goal_actions_persist_and_accept_codex_objective_keys() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path().join("data"));
        let mut session = AgentSession::create(run_config(directory.path()), store).unwrap();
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
        let snapshot = session.session_read_handle().unwrap().load_flat().unwrap();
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

        // `edit` also raises or clears the limits without touching the objective.
        let budgeted = session
            .apply_goal_action(&json!({
                "action": "edit",
                "token_budget": 5000,
                "automatic_turn_limit": 20
            }))
            .unwrap();
        assert!(
            budgeted.message.contains("token budget set to 5000"),
            "{budgeted:?}"
        );
        let goal = session.goal_state().current().unwrap();
        assert_eq!(goal.token_budget, Some(5000));
        assert_eq!(goal.automatic_turn_limit, Some(20));
        assert_eq!(goal.title, "Align /goal exactly");
        session
            .apply_goal_action(&json!({"action": "edit", "token_budget": null}))
            .unwrap();
        assert_eq!(session.goal_state().current().unwrap().token_budget, None);

        let error = session
            .apply_goal_action(&json!({"action": "edit", "objective": "  "}))
            .unwrap_err();
        assert!(
            error.to_string().contains("requires an objective"),
            "{error:#}"
        );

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

        let snapshot = session.session_read_handle().unwrap().load_flat().unwrap();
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
    fn plan_actions_persist_and_resume_with_the_previous_preset() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.permission_preset = Some(PermissionPreset::ApproveForMe);
        let mut session =
            AgentSession::create_with_id(config.clone(), store.clone(), SessionId::new()).unwrap();
        session.persist_pending_for_test().unwrap();
        assert!(!session.plan_state().is_active());
        assert_eq!(session.permission_preset(), PermissionPreset::ApproveForMe);

        session.apply_plan_action(&json!({"action": "on"})).unwrap();
        assert!(session.plan_state().is_active());
        assert_eq!(session.permission_preset(), PermissionPreset::ReadOnly);
        session
            .apply_plan_action(&json!({"action": "set", "plan": "1. Add the gate"}))
            .unwrap();
        assert_eq!(session.plan_state().plan(), Some("1. Add the gate"));
        let id = session.session_id().unwrap();
        drop(session);

        let mut resumed = AgentSession::resume(config, store.clone(), id).unwrap();
        assert!(resumed.plan_state().is_active());
        assert_eq!(resumed.plan_state().plan(), Some("1. Add the gate"));
        assert_eq!(resumed.permission_preset(), PermissionPreset::ReadOnly);

        resumed
            .apply_plan_action(&json!({"action": "off"}))
            .unwrap();
        assert_eq!(resumed.permission_preset(), PermissionPreset::ApproveForMe);

        // A persisted inactive plan must not keep a session in read-only mode
        // after it is resumed.
        let mut inactive_config = run_config(directory.path());
        inactive_config.permission_preset = Some(PermissionPreset::ApproveForMe);
        let mut inactive =
            AgentSession::create_with_id(inactive_config.clone(), store.clone(), SessionId::new())
                .unwrap();
        inactive.persist_pending_for_test().unwrap();
        inactive
            .apply_plan_action(&json!({"action": "on"}))
            .unwrap();
        inactive
            .apply_plan_action(&json!({"action": "off"}))
            .unwrap();
        let inactive_id = inactive.session_id().unwrap();
        drop(inactive);
        let resumed_inactive = AgentSession::resume(inactive_config, store, inactive_id).unwrap();
        assert!(!resumed_inactive.plan_state().is_active());
        assert_eq!(
            resumed_inactive.permission_preset(),
            PermissionPreset::ApproveForMe
        );
    }

    #[test]
    fn plan_actions_switch_the_command_executor_sandbox_mode() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = run_config(directory.path());
        config.permission_preset = Some(PermissionPreset::AskForApproval);
        let mut session = AgentSession::new(config).unwrap();
        assert_eq!(
            session.permission_preset(),
            PermissionPreset::AskForApproval
        );
        assert_eq!(
            session.permission.effective_sandbox_mode(),
            SandboxMode::WorkspaceWrite
        );
        assert_eq!(
            session.command_executor_sandbox_mode,
            SandboxMode::WorkspaceWrite
        );

        session.apply_plan_action(&json!({"action": "on"})).unwrap();
        assert_eq!(session.permission_preset(), PermissionPreset::ReadOnly);
        assert_eq!(
            session.permission.effective_sandbox_mode(),
            SandboxMode::ReadOnly
        );
        assert_eq!(session.command_executor_sandbox_mode, SandboxMode::ReadOnly);

        session
            .apply_plan_action(&json!({"action": "off"}))
            .unwrap();
        assert_eq!(
            session.permission_preset(),
            PermissionPreset::AskForApproval
        );
        assert_eq!(
            session.permission.effective_sandbox_mode(),
            SandboxMode::WorkspaceWrite
        );
        assert_eq!(
            session.command_executor_sandbox_mode,
            SandboxMode::WorkspaceWrite
        );
    }

    #[test]
    fn set_permission_preset_switches_the_executor_sandbox_mode() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = run_config(directory.path());
        config.permission_preset = Some(PermissionPreset::AskForApproval);
        let mut session = AgentSession::new(config).unwrap();

        session.set_permission_preset(PermissionPreset::ReadOnly);
        assert_eq!(session.permission_preset(), PermissionPreset::ReadOnly);
        assert_eq!(session.permission_mode, PermissionMode::ReadOnly);
        assert_eq!(session.command_executor_sandbox_mode, SandboxMode::ReadOnly);

        session.set_permission_preset(PermissionPreset::FullAccess);
        assert_eq!(session.permission_preset(), PermissionPreset::FullAccess);
        assert_eq!(session.permission_mode, PermissionMode::Allow);
        assert_eq!(
            session.command_executor_sandbox_mode,
            SandboxMode::DangerFullAccess
        );
    }

    #[tokio::test]
    async fn direct_rpc_bash_is_denied_in_plan_mode_without_a_sandbox() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = run_config(directory.path());
        config.permission_preset = Some(PermissionPreset::AskForApproval);
        let mut session = AgentSession::new(config).unwrap();
        session.apply_plan_action(&json!({"action": "on"})).unwrap();
        session.permission.sandbox_active = false;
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
        session.persist_pending_for_test().unwrap();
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
        resumed.persist_pending_for_test().unwrap();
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
        session.persist_pending_for_test().unwrap();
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
        created.persist_pending_for_test().unwrap();
        let id = created.session_id().unwrap();
        assert_eq!(vanora_core_session_cwd(&store, id), Some(project.clone()));
        drop(created);

        let mut resumed = AgentSession::resume(run_config(&elsewhere), store.clone(), id).unwrap();
        assert_eq!(resumed.tool_dir, project);
        let mut output = String::new();
        let result = resumed
            .execute_bash_rpc(
                print_working_directory_command(),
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
            printed_directory(&result.output),
            project,
            "bash must start in the session working directory"
        );
        assert_eq!(printed_directory(&output), project);

        let explicit =
            AgentSession::resume_with_tool_dir(run_config(&elsewhere), store, id).unwrap();
        assert_eq!(explicit.tool_dir, elsewhere);
    }

    /// A command that prints the shell's working directory as a native path.
    fn print_working_directory_command() -> &'static str {
        #[cfg(windows)]
        {
            match crate::tool_shell::tool_shell().kind() {
                crate::tool_shell::ToolShellKind::WindowsPowerShell => "(Get-Location).Path",
                // Git Bash's `pwd` prints `/c/...`; `-W` prints `C:/...`.
                _ => "pwd -W",
            }
        }
        #[cfg(not(windows))]
        {
            "pwd"
        }
    }

    /// The directory a shell printed. Windows spells one directory several
    /// ways (`C:/x`, `C:\x`, `\\?\C:\x`), so there it is canonicalized.
    fn printed_directory(output: &str) -> PathBuf {
        let path = PathBuf::from(output.trim());
        if cfg!(windows) {
            path.canonicalize().unwrap_or(path)
        } else {
            path
        }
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
        session.persist_pending_for_test().unwrap();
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
        session.persist_pending_for_test().unwrap();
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
    fn persistent_append_keeps_the_read_snapshot_in_sync() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let session = store.create(SessionMetadata::empty()).unwrap();
        let read_snapshot = Arc::new(Mutex::new(session.clone()));
        let persistence = Persistence::existing(store.clone(), session.id);

        for text in ["first", "second", "third"] {
            let entry = persistence
                .append(&read_snapshot, "message", json!(text), false)
                .unwrap();
            let local = read_snapshot.lock().unwrap().clone();
            assert_eq!(local.entries.last(), Some(&entry));
            assert_eq!(local.active_leaf, Some(entry.id));
            assert_eq!(local, store.load(session.id).unwrap());
        }

        // An append this persistence handle did not see leaves the in-memory
        // copy behind, forcing the next append to reload the stored session.
        store
            .append(session.id, "message", json!("elsewhere"))
            .unwrap();
        assert_eq!(read_snapshot.lock().unwrap().entries.len(), 3);
        assert_eq!(store.load(session.id).unwrap().entries.len(), 4);
        let entry = persistence
            .append(&read_snapshot, "message", json!("after elsewhere"), false)
            .unwrap();
        let local = read_snapshot.lock().unwrap().clone();
        assert_eq!(local.entries.last(), Some(&entry));
        assert_eq!(local, store.load(session.id).unwrap());
        assert_eq!(local.entries.len(), 5);
    }

    #[test]
    fn snapshot_reuses_the_in_memory_copy_until_the_store_changes() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let session = store.create(SessionMetadata::empty()).unwrap();
        let read_snapshot = Arc::new(Mutex::new(session.clone()));
        let persistence = Persistence::existing(store.clone(), session.id);

        let first = persistence
            .append(&read_snapshot, "message", json!("first"), false)
            .unwrap();
        let cached = persistence.snapshot(&read_snapshot).unwrap();
        assert_eq!(persistence.load_count(), 0);
        assert_eq!(cached.entries.last(), Some(&first));
        assert_eq!(cached, read_snapshot.lock().unwrap().clone());

        // The in-memory leaf no longer describes the file this handle wrote.
        read_snapshot.lock().unwrap().active_leaf = None;
        let reloaded = persistence.snapshot(&read_snapshot).unwrap();
        assert_eq!(persistence.load_count(), 1);
        assert_eq!(reloaded.active_leaf, Some(first.id));

        // An append from another handle changes the file the remembered state
        // proved, so the next read must load the new entry.
        let elsewhere = store
            .append(session.id, "message", json!("elsewhere"))
            .unwrap();
        let reloaded = persistence.snapshot(&read_snapshot).unwrap();
        assert_eq!(persistence.load_count(), 2);
        assert_eq!(reloaded.entries.last(), Some(&elsewhere));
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
    fn session_cost_groups_every_usage_kind_under_the_header_model() {
        let entries = vec![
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
                        "usage": {"input_tokens": 10, "cost": {"total": 0.5}}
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
                        "replay": {"usage": {"cacheRead": 3, "cost": {"total": 0.25}}}
                    }
                }),
            },
            SessionEntry {
                id: EntryId::new(),
                parent_id: None,
                created_at_ms: 0,
                kind: COMPACTION_ENTRY_KIND.to_owned(),
                data: json!({
                    "summary": "Earlier work",
                    "tokensBefore": 100,
                    "fromHook": false,
                    "usage": {"input_tokens": 4, "cost": {"total": 0.25}}
                }),
            },
        ];
        let snapshot = SessionSnapshot {
            id: SessionId::new(),
            created_at_ms: 0,
            metadata: SessionMetadata::new(json!({"provider": "anthropic", "model": "claude-x"})),
            entries,
            active_leaf: None,
        };

        let stats = compute_session_stats(&snapshot, None);

        assert_eq!(stats.cost, 1.0);
        assert_eq!(stats.cost_by_model.len(), 1);
        assert_eq!(
            stats.cost_by_model.get("anthropic/claude-x").copied(),
            Some(1.0)
        );
        assert_eq!(stats.cache_rebilled, 0.0);
    }

    #[test]
    fn session_cost_follows_model_change_entries() {
        let entries = vec![
            SessionEntry {
                id: EntryId::new(),
                parent_id: None,
                created_at_ms: 0,
                kind: "message".to_owned(),
                data: json!({
                    "type": "assistant",
                    "payload": {
                        "text": "first",
                        "tool_calls": [],
                        "usage": {"input_tokens": 10, "cost": {"total": 0.5}}
                    }
                }),
            },
            SessionEntry {
                id: EntryId::new(),
                parent_id: None,
                created_at_ms: 0,
                kind: "model_change".to_owned(),
                data: json!({"provider": "openai", "modelId": "gpt-5"}),
            },
            SessionEntry {
                id: EntryId::new(),
                parent_id: None,
                created_at_ms: 0,
                kind: "message".to_owned(),
                data: json!({
                    "type": "assistant",
                    "payload": {
                        "text": "second",
                        "tool_calls": [],
                        "usage": {"input_tokens": 20, "cost": {"total": 1.5}}
                    }
                }),
            },
        ];
        let snapshot = SessionSnapshot {
            id: SessionId::new(),
            created_at_ms: 0,
            metadata: SessionMetadata::new(json!({"provider": "anthropic", "model": "claude-x"})),
            entries,
            active_leaf: None,
        };

        let stats = compute_session_stats(&snapshot, None);

        assert_eq!(stats.cost, 2.0);
        assert_eq!(
            stats.cost_by_model.get("anthropic/claude-x").copied(),
            Some(0.5)
        );
        assert_eq!(stats.cost_by_model.get("openai/gpt-5").copied(), Some(1.5));
        assert_eq!(stats.cost_by_model.len(), 2);
    }

    #[test]
    fn session_cost_uses_unknown_without_a_model_label() {
        let entries = vec![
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
                        "usage": {"input_tokens": 10, "cost": {"total": 0.4}}
                    }
                }),
            },
            // Usage without a reported cost must not create a bucket.
            SessionEntry {
                id: EntryId::new(),
                parent_id: None,
                created_at_ms: 0,
                kind: "message".to_owned(),
                data: json!({
                    "type": "assistant",
                    "payload": {
                        "text": "free",
                        "tool_calls": [],
                        "usage": {"input_tokens": 5}
                    }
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

        assert_eq!(stats.cost, 0.4);
        assert_eq!(stats.cost_by_model.len(), 1);
        assert_eq!(stats.cost_by_model.get("unknown").copied(), Some(0.4));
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
        session.persist_pending_for_test().unwrap();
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
        session.persist_pending_for_test().unwrap();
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
        session.persist_pending_for_test().unwrap();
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
        session.persist_pending_for_test().unwrap();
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
        session.persist_pending_for_test().unwrap();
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
        created.persist_pending_for_test().unwrap();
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
        session.persist_pending_for_test().unwrap();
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
        session.persist_pending_for_test().unwrap();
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
        session.persist_pending_for_test().unwrap();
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

        let view = session.session_read_handle().unwrap().load_flat().unwrap();
        let label = &view.labels[&message.id.to_string()];
        assert_eq!(label.label, "checkpoint");
        assert_eq!(label.timestamp_ms, label_entry.created_at_ms);
        assert_eq!(view.fork_messages.len(), 1);
        assert_eq!(view.stats.total_messages, 1);
        let tree = view
            .nested_tree(SessionTreeOrder::Append, 64, Value::clone)
            .unwrap();
        let node = tree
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
        session.persist_pending_for_test().unwrap();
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
        session.persist_pending_for_test().unwrap();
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
    use crate::model_selection::{
        clamp_thinking_level, model_cycle_index, scoped_model_cycle_index,
    };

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
            auto_resize_images: true,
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
        let entry = append_session_entry_with_trigger(
            session.persistence.as_ref(),
            &session.read_snapshot,
            "message",
            serde_json::to_value(&message).unwrap(),
            message.starts_conversation(),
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
        session.persist_pending_for_test().unwrap();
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

    fn goal_session(directory: &Path, transport: &Arc<SummaryTransport>) -> AgentSession {
        let store = SessionStore::from_data_dir(directory.join("data"));
        let mut config = run_config(directory);
        config.request_options.http_transport = Some(transport.clone());
        AgentSession::create(config, store).unwrap()
    }

    async fn prompt_session(session: &mut AgentSession) -> Vec<AgentEvent> {
        let mut events = Vec::new();
        session
            .prompt("start".to_owned(), &mut |event| {
                events.push(event);
                Ok(())
            })
            .await
            .expect("prompt");
        events
    }

    fn request_bodies(transport: &SummaryTransport) -> Vec<String> {
        transport
            .requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter_map(|request| request.body.clone())
            .map(|body| String::from_utf8(body).expect("utf-8 request body"))
            .collect()
    }

    #[tokio::test]
    async fn goal_continuation_uses_developer_turns_and_counts_the_user_pass() {
        let directory = tempfile::tempdir().unwrap();
        let transport = Arc::new(SummaryTransport::new("idle"));
        let mut session = goal_session(directory.path(), &transport);
        session
            .apply_goal_action(&json!({"action": "set", "objective": "Finish the migration"}))
            .unwrap();

        let events = prompt_session(&mut session).await;

        let goal = session.goal_state().current().expect("goal").clone();
        assert_eq!(goal.status, GoalStatus::Blocked);
        assert_eq!(goal.tokens_used, 360);
        assert_eq!(goal.automatic_turns, 2);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::GoalTodoStateChanged { .. }))
        );

        // The empty user pass counts toward the three-turn audit, so two
        // automatic continuation turns finish it.
        let bodies = request_bodies(&transport);
        assert_eq!(bodies.len(), 3, "{bodies:?}");
        for body in bodies.iter().skip(1) {
            let request: Value = serde_json::from_str(body).expect("request json");
            let input = request["input"].as_array().expect("input items");
            // The continuation carries instruction authority: developer when the
            // model supports that role, system otherwise. Never a user turn.
            let continuation = input
                .iter()
                .rev()
                .find(|item| {
                    matches!(item["role"].as_str(), Some("developer" | "system"))
                        && item
                            .to_string()
                            .contains("Continue working toward the active goal")
                })
                .unwrap_or_else(|| panic!("no continuation instruction in {body}"));
            assert!(continuation.is_object());
            assert_eq!(
                input.iter().filter(|item| item["role"] == "user").count(),
                1,
                "{body}"
            );
        }

        // Continuations stay out of the transcript: one user turn, two
        // developer turns.
        let user_turns = session
            .messages
            .iter()
            .filter(|message| {
                matches!(
                    message,
                    model::Message::UserAt { .. } | model::Message::UserWithImages { .. }
                )
            })
            .count();
        let developer_turns = session
            .messages
            .iter()
            .filter(|message| matches!(message, model::Message::Developer { .. }))
            .count();
        assert_eq!(user_turns, 1);
        assert_eq!(developer_turns, 2);
    }

    #[test]
    fn goal_activity_requires_a_successful_tool_result() {
        assert!(!turn_had_tool_activity(&[]));
        assert!(!turn_had_tool_activity(&[json!({"isError": true})]));
        assert!(!turn_had_tool_activity(&[
            json!({"isError": true}),
            json!({"content": "no result flag"})
        ]));
        assert!(turn_had_tool_activity(&[
            json!({"isError": true}),
            json!({"isError": false})
        ]));
    }

    #[tokio::test]
    async fn goal_persistence_only_writes_contract_changes_and_usage_steps() {
        let directory = tempfile::tempdir().unwrap();
        let transport = Arc::new(SummaryTransport::new("idle"));
        let mut session = goal_session(directory.path(), &transport);
        session
            .apply_goal_action(&json!({"action": "set", "objective": "Throttled writes"}))
            .unwrap();
        let set_entries = session
            .read_snapshot
            .lock()
            .unwrap()
            .active_branch()
            .unwrap()
            .into_iter()
            .filter(|entry| entry.kind == "goal_state")
            .count();

        prompt_session(&mut session).await;

        let entries = session
            .read_snapshot
            .lock()
            .unwrap()
            .active_branch()
            .unwrap()
            .into_iter()
            .filter(|entry| entry.kind == "goal_state")
            .count();
        // The set wrote one entry. Intermediate passes stay below 1000 tokens
        // and 30 seconds; only the final blocked status adds a checkpoint.
        assert_eq!(entries, set_entries + 1, "goal_state entries");
    }

    #[tokio::test]
    async fn goal_budget_stops_continuation_and_tells_the_model_to_wrap_up() {
        let directory = tempfile::tempdir().unwrap();
        let transport = Arc::new(SummaryTransport::new("idle"));
        let mut session = goal_session(directory.path(), &transport);
        session
            .apply_goal_action(
                &json!({"action": "set", "objective": "Bounded work", "token_budget": 100}),
            )
            .unwrap();

        prompt_session(&mut session).await;

        let goal = session.goal_state().current().expect("goal").clone();
        assert_eq!(goal.status, GoalStatus::BudgetLimited);
        assert_eq!(goal.tokens_used, 120);
        assert_eq!(request_bodies(&transport).len(), 1);
        assert!(matches!(
            session.messages.last(),
            Some(model::Message::Developer { text, .. })
                if text.contains("reached its token budget")
        ));
    }

    #[tokio::test]
    async fn paused_goal_does_not_continue() {
        let directory = tempfile::tempdir().unwrap();
        let transport = Arc::new(SummaryTransport::new("idle"));
        let mut session = goal_session(directory.path(), &transport);
        session
            .apply_goal_action(&json!({"action": "set", "objective": "Paused work"}))
            .unwrap();
        session
            .apply_goal_action(&json!({"action": "pause"}))
            .unwrap();

        prompt_session(&mut session).await;

        assert_eq!(
            session.goal_state().current().unwrap().status,
            GoalStatus::Paused
        );
        assert_eq!(request_bodies(&transport).len(), 1);
    }

    #[tokio::test]
    async fn plan_mode_suppresses_goal_continuation() {
        let directory = tempfile::tempdir().unwrap();
        let transport = Arc::new(SummaryTransport::new("idle"));
        let mut session = goal_session(directory.path(), &transport);
        session
            .apply_goal_action(&json!({"action": "set", "objective": "Plan first"}))
            .unwrap();
        session.apply_plan_action(&json!({"action": "on"})).unwrap();

        prompt_session(&mut session).await;

        assert_eq!(request_bodies(&transport).len(), 1);
        assert_eq!(
            session.goal_state().current().unwrap().status,
            GoalStatus::Active
        );
    }

    #[tokio::test]
    async fn cancelling_a_goal_run_pauses_the_goal() {
        let directory = tempfile::tempdir().unwrap();
        let transport = Arc::new(SummaryTransport::new("idle"));
        let mut session = goal_session(directory.path(), &transport);
        session
            .apply_goal_action(&json!({"action": "set", "objective": "Interrupted work"}))
            .unwrap();
        let cancellation = CancellationToken::new();
        cancellation.cancel();

        let mut events = Vec::new();
        session
            .prompt_with_cancel("start".to_owned(), &cancellation, &mut |event| {
                events.push(event);
                Ok(())
            })
            .await
            .unwrap();

        assert_eq!(
            session.goal_state().current().unwrap().status,
            GoalStatus::Paused
        );
        assert_eq!(request_bodies(&transport).len(), 0);
    }

    #[tokio::test]
    async fn continue_goal_runs_until_a_stop_condition() {
        let directory = tempfile::tempdir().unwrap();
        let transport = Arc::new(SummaryTransport::new("idle"));
        let mut session = goal_session(directory.path(), &transport);
        session
            .apply_goal_action(&json!({"action": "set", "objective": "Start on set"}))
            .unwrap();

        let cancellation = CancellationToken::new();
        let mut events = Vec::new();
        let ran = session
            .continue_goal(&cancellation, &mut |event| {
                events.push(event);
                Ok(())
            })
            .await
            .expect("continue goal");

        assert!(ran);
        // The set-triggered turn plus two automatic turns; the third empty turn
        // blocks the goal.
        assert_eq!(request_bodies(&transport).len(), 3);
        assert_eq!(
            session
                .messages
                .iter()
                .filter(|message| matches!(message, model::Message::Developer { .. }))
                .count(),
            3
        );
        assert_eq!(
            session.goal_state().current().unwrap().status,
            GoalStatus::Blocked
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::GoalTodoStateChanged { .. }))
        );
    }

    #[tokio::test]
    async fn goal_context_reaches_the_system_prompt_while_active() {
        let directory = tempfile::tempdir().unwrap();
        let transport = Arc::new(SummaryTransport::new("idle"));
        let mut session = goal_session(directory.path(), &transport);
        session
            .apply_goal_action(&json!({
                "action": "set",
                "objective": "Ship the retry policy",
                "success_criteria": "adapter tests pass",
                "token_budget": 100
            }))
            .unwrap();

        prompt_session(&mut session).await;

        let bodies = request_bodies(&transport);
        let body = &bodies[0];
        assert!(body.contains("Ship the retry policy"), "{body}");
        assert!(body.contains("adapter tests pass"), "{body}");
    }
}
