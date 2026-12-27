//! Shared runtime behind the Vanora front ends: the agent loop, providers,
//! tools, permissions, sessions, and storage used by both the CLI and the TUI.

mod action_review;
mod agent;
mod apply_patch;
mod auto_review;
mod browser_use;
pub mod bug_report;
mod checkpoint_snapshot;
pub mod classifier;
mod classifier_cloudflare_system_one;
mod classifier_llama_cpp;
mod classifier_openai_decisions;
mod classifier_radius;
mod classifier_transport;
mod classifier_typesafe;
mod codemode;
mod codemode_declarations;
mod command_words;
mod computer_use;
mod computer_use_control;
mod computer_use_transport;
mod context_files;
mod control;
pub mod daemon;
pub mod durable_agent;
mod events;
mod export_html;
pub mod goal;
mod goal_files;
pub mod host_capacity;
pub mod host_task_files;
mod html_preview;
pub mod images;
pub mod interaction;
mod js_sandbox;
mod lease;
mod lsp;
mod mcp;
pub mod mcp_server;
mod model;
pub mod model_catalog;
mod model_config;
mod model_scope;
mod model_selection;
pub mod multi_user;
pub mod notification;
mod path_completion;
pub mod permissions;
mod persistence;
pub mod pi_events;
mod plan_quota;
pub mod plugins;
pub mod privacy;
mod program;
mod prompt_templates;
mod provider;
mod queue;
mod rpc_bash;
mod sandbox;
pub(crate) use sandbox::OS_SANDBOX_DISABLED;
pub use sandbox::admin as sandbox_admin;
mod schema;
pub mod self_update;
mod session;
mod session_checkpoint;
mod session_config;
mod session_history;
mod session_model;
mod session_prompt;
mod session_read;
pub mod session_rpc;
mod session_search;
pub mod session_share;
mod session_title;
mod session_tree;
mod settings;
mod side_question;
mod skills;
pub mod storage;
pub mod subagent_history;
pub mod subagent_request;
pub mod subagent_runtime;
mod subagent_workspace;
pub mod subagents;
mod team;
mod termux;
pub use termux::is_termux;
pub mod projects;
pub mod todo;
mod tool_command;
mod tool_fs;
mod tool_image;
mod tool_sampling;
mod tool_shell;
pub mod tools;
pub(crate) mod vanora_message;
mod workflow;
pub mod workspace_resources;
pub mod workspace_trust;
pub use projects::{MAX_DIRECTORIES, Project, ProjectStore, ProjectVariable};

/// Generate a new Project identifier: a UUID without braces, like a session ID.
pub fn new_project_id() -> String {
    crate::runtime::storage::transcript::SessionId::new().to_string()
}

use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{fmt, str::FromStr};
use tokio::sync::watch;

use crate::runtime::model_selection::{
    AgentSettings, agent_settings_value, apply_pending_switches, clamp_thinking_level,
    configured_model_for_persisted_selection, configured_model_for_selection,
    configured_model_snapshot, merge_provider_request_options, model_info_value,
    model_record_for_identity, next_cycle_target, next_thinking_level,
    normalized_thinking_selection, persisted_session_settings, persisted_thinking_selection,
    prepare_model_switch, session_credential_type, supported_thinking_levels, thinking_level_name,
    thinking_selection_entry, thinking_selection_from_name,
};
use crate::runtime::permissions::{
    PermissionPreset, PermissionRules, PlanState, SandboxMode, SessionPermissions,
};
use crate::runtime::queue::QueueRunState;
use crate::runtime::sandbox::{SandboxCommandExecutor, SandboxExecutorConfig};
use crate::runtime::session_read::{SessionNameState, compute_session_stats};
use crate::runtime::subagent_runtime::BackgroundSubagentManager;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use crate::protocol::{
    MessageAuthor, MessageIntent, ParticipantRole, RoomMessageClass, SessionParticipant,
};
pub use action_review::{
    ActionReviewDecision, ActionReviewMode, ActionReviewRecord, ActionReviewSettings,
    RequiredAction,
};
pub use classifier::{
    ClassifierAnswer, ClassifierApi, ClassifierBoolCriteria, ClassifierChoiceQuestion,
    ClassifierCompat, ClassifierContext, ClassifierCost, ClassifierCostTier, ClassifierFuture,
    ClassifierImage, ClassifierImageInput, ClassifierInputModality, ClassifierModel,
    ClassifierOptions, ClassifierOrderedMap, ClassifierPayloadHook, ClassifierPayloadHookFuture,
    ClassifierProvider, ClassifierQuestion, ClassifierResponseHook, ClassifierResponseHookFuture,
    ClassifierResult, ClassifierScoreQuestion, ClassifierStopReason, ClassifierUsage,
    ClassifierUsageCost,
};
pub use control::{CancellationToken, RetryControlHandle};
pub(crate) use events::subscribed_plugin_notification;
pub use events::{
    AgentEvent, AssistantStreamEvent, CompactionReason, ManualCompactionResult, ProviderUsage,
    ProviderUsageCost,
};
pub use export_html::{
    SessionExportFormat, check_export_destination, export_saved_session_html,
    resolve_session_export_path, write_session_html,
};
pub use goal::{Goal, GoalPolicy, GoalState, GoalStatus};
pub use html_preview::{HtmlPreviewInfo, session_html_preview, valid_html_preview_id};
pub use interaction::{
    AskAnswer, AskOption, AskQuestion, InteractionClient, InteractionEvent, InteractionIdAllocator,
    InteractionKind, InteractionReceiver, InteractionRequest, InteractionResponse,
    InteractionTarget, PermissionDecision, PlanDecision,
};
pub use mcp::{McpAuthConfig, McpConfig, McpConfigFile, McpServerConfig, McpToolExposure};
pub use multi_user::{MultiUserContext, SuperAgentTurnMode};
pub use plan_quota::{
    PlanQuota, PlanQuotaWindow, plan_quota_from_codex_usage, plan_quota_from_headers,
};
pub use privacy::SecretRedactor;
/// Session-only payload that lets the TUI replay an RPC `!` command as a bash box.
pub const RPC_BASH_DATA_FIELD: &str = "vanoraBash";
pub use crate::protocol::{BackgroundProcessSnapshot, BackgroundProcessStatus};
pub use browser_use::{BrowserControl, BrowserStatus};
pub use computer_use::{serve_computer_use_mcp, serve_computer_use_mcp_with_clipboard};
pub use computer_use_control::ComputerUseControl;
pub(crate) use mcp::{
    list_server_tools, mcp_tool_name, servers_started_unasked, test_server_connection,
};
pub use model::{ImageContent, RUNTIME_NOTIFICATION_TYPE, RawImageContent};
pub use model_catalog::{
    ModelCapabilities, ModelCost, ModelCostTier, ModelImageInputLimits, ModelImageResizeOptions,
    ModelInputLimits, ModelRecord, PromptCacheLifetimes, classifier_models, find_classifier_model,
    find_image_model, find_static_model, image_models, replace_dynamic_provider_classifier_models,
    replace_dynamic_provider_image_models, replace_dynamic_provider_models, static_image_models,
    static_models,
};
pub use model_config::{
    MODEL_CATALOG_REFRESH_TIMEOUT_MS, ModelCatalogRefreshError, ModelConfig,
    refresh_provider_model_catalog, refresh_provider_model_catalog_with_diagnostics,
    refresh_provider_model_catalog_with_timeout, restore_cached_model_catalogs,
    strip_json_comments,
};
pub use model_scope::{
    ModelScopeDiagnostic, ModelScopeDiagnosticCode, ResolvedModelScope, ScopedModel,
    ScopedModelDefaults, resolve_model_scope, scoped_model_patterns,
};
pub use model_selection::{PersistedModelSelection, persisted_model_selection};
pub(crate) use model_selection::{UnavailableModel, apply_thinking_selection};
pub use notification::{
    TaskCompletionNotification, TaskCompletionNotificationMode, TaskCompletionOutcome,
    TaskCompletionSummary, TaskCompletionTracker, notify_task_completion,
    task_completion_notification, task_completion_summary,
};
pub use path_completion::complete_workspace_paths;
pub(crate) use persistence::{
    ANNOUNCED_PERMISSIONS_FIELD, Persistence, active_conversation, active_message_entry_ids,
    append_conversation_message, append_session_entry, append_session_entry_with_trigger,
    apply_session_working_directory, decode_persisted_session, empty_session_snapshot,
    session_metadata, session_metadata_with_project,
};
pub use persistence::{
    pi_iso_timestamp, session_additional_workspace_directories, session_project_id,
    session_working_directory,
};
pub use prompt_templates::{PromptTemplateCommand, PromptTemplateScope, PromptTemplates};
pub(crate) use provider::login::device_login;
pub use provider::login::{
    LoginAuthType, LoginCredentialStatus, LoginInfoLink, LoginInteraction, LoginNotice,
    LoginOptions, LoginOutcome, LoginPrompt, LoginPromptOption, LoginProviderInfo,
    account_device_key, authenticated_provider_ids, ensure_account_device_key, login_auth_types,
    login_device_id, login_device_id_at, login_provider_models, login_provider_name,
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
    RadiusGatewayConfig, RadiusGatewayModel, ResolvedProviderAuth, ResponsesCompactionMode,
    SamplingParams, SecretString, SimpleStreamOptions, StandardUserAgent, StreamOptions,
    ThinkingBudgets, ThinkingLevel, ToolChoice, UserAgentMode, all_providers,
    apply_configured_model_auth, check_provider_auth, configured_chat_models,
    configured_chat_models_for_provider, configured_chat_models_with_config,
    configured_chat_models_with_diagnostics, fetch_radius_gateway_config,
    finish_credential_refreshes, load_legacy_radius_gateway_config,
    radius_gateway_classifier_models, radius_gateway_image_models, radius_gateway_models,
    radius_models_store_entry, radius_typed_models_store_entry,
    resolve_pi_credential_auth_for_gateway, resolve_pi_credential_token,
    resolve_pi_credential_token_for_gateway, resolve_provider_auth, resolve_vanora_relay_token,
    select_configured_chat_model,
};
pub use provider::{configure_http_idle_timeout, http_client_builder, http_idle_timeout_ms};
pub use queue::{AgentQueueHandle, BackgroundInput, ProcessCheck};
pub(crate) use rpc_bash::persist_completed_rpc_bash_results;
pub use rpc_bash::{
    BashControlHandle, BashExecutionResult, RpcBashExecutionHandle, RpcBashExecutionTask,
};
#[cfg(test)]
pub(crate) use session::active_system_prompt;
pub(crate) use session::rebuild_command_executor_for_session;
pub use session::{
    AgentSession, GoalActionResult, SessionGoalControl, SessionPermissionControl,
    goal_action_starts_run,
};
#[cfg(test)]
pub(crate) use session_config::legacy_permission_preset;
pub use session_config::{
    AgentQueueSnapshot, AgentQueueStatus, ClearedQueue, CodeModeMode, PermissionMode,
    PromptBehavior, PromptDisposition, QueueMode, QueuedInputDisposition, RunConfig,
    SIGNED_OUT_MODEL_ID, SessionDefaults, SessionStartConfig, SubagentLifecycle, ToolExecutionMode,
    is_signed_out_model, select_host_chat_model, signed_out_placeholder_model,
};
pub(crate) use session_config::{
    DEFAULT_COMPACTION_KEEP_RECENT_TOKENS, DEFAULT_COMPACTION_RESERVE_TOKENS,
    DEFAULT_RETRY_BASE_DELAY_MS, DEFAULT_RETRY_MAX_AGENT_DELAY_MS, DEFAULT_RETRY_MAX_RETRIES,
    RuntimeProviderOverrides, SubagentConfig, permission_axes_for_config,
};
pub use session_history::{SessionHistoryPage, session_history_page};
pub use session_model::{
    ModelCycleDirection, ModelSpeed, PendingSwitchHandle, SessionModelCatalog, ThinkingSelection,
    codex_model_fast_description, codex_model_supports_fast,
};
pub(crate) use session_model::{model_info_with_speed, selected_model_speed};
#[cfg(test)]
pub(crate) use session_prompt::goal_turn_has_activity;
pub use session_prompt::{PromptRunResult, run};
pub(crate) use session_read::{CompactionActivityGuard, SessionReadSource};
pub use session_read::{
    ImageAutoResizeHandle, MIN_TIMED_RESPONSE_MS, MIN_TIMED_TOKENS, SessionCacheUsage,
    SessionNameHandle, SessionReadHandle, SessionReadSnapshot, SessionStatsSnapshot,
    SessionStatsTokens, SessionTokenSpeed, SessionTreeOrder, session_message_event_value,
};
pub use session_search::{
    DEFAULT_SESSION_SEARCH_LIMIT, SessionSearchCache, SessionSearchContext, SessionSearchEntry,
    SessionSearchHit, SessionSearchRole, list_session_history, list_session_history_filtered,
    load_session_for_search, read_history_search_snapshot, read_session_history_for_search,
    search_branch, search_session_history, search_session_history_cached,
    search_session_history_filtered, search_session_history_unscoped,
    validate_session_search_limit, validate_session_search_query,
};
pub use session_title::{PendingSessionTitleUsage, SessionTitle, SessionTitleSource};
pub use session_tree::{
    NavigateTreeOptions, NavigateTreeResult, SessionForkPosition, SessionForkResult,
    SessionForkSelectionError, SessionForkTarget, prepare_session_fork,
    prepare_session_fork_with_auth, restore_fork_run_config, restore_session_run_config,
    restore_session_run_config_with_auth, restore_session_run_config_with_auth_and_resolution,
    restore_session_run_config_with_resolution, select_session_fork_target,
};
pub(crate) use session_tree::{
    restore_session_run_config_indexed_with_auth, run_config_for_selection,
};
pub(crate) use settings::read_user_settings_value;
pub use settings::{
    CompactionModelOverride, DEFAULT_HTTP_IDLE_TIMEOUT_MS, ProviderRetrySettings, VanoraSettings,
    clear_enabled_models, clear_enabled_models_at, edit_settings_value_at, environment_limit_from,
    format_http_idle_timeout, http_idle_timeout_at, image_auto_resize_default_at,
    persist_anthropic_extra_usage_warning_at, persist_enabled_models, persist_enabled_models_at,
    persist_http_idle_timeout_at, persist_install_telemetry_at, persist_model_thinking_level_at,
    persist_preferred_transport_at, persist_subagent_role_model_at,
    read_anthropic_extra_usage_warning_at, read_install_telemetry_at,
    read_model_thinking_levels_at, read_preferred_transport_at, read_settings_value_at,
    repair_saved_model_references_at, set_image_auto_resize_default_at, set_settings_value_at,
    user_settings_path,
};
pub use settings::{patch_user_settings_at, settings_revision_at};
pub use side_question::{SideAnswer, SideQuestionRecord, SideQuestionSource};
pub use skills::{Skill, SkillCatalog};
pub use storage::transcript::{
    AppendedSessionEntry, BRANCH_SUMMARY_ENTRY_KIND, BranchSummaryData, COMPACTION_ENTRY_KIND,
    CompactionEntryData, EntryId, SessionEntry, SessionEntryLabel, SessionError, SessionId,
    SessionImport, SessionMetadata, SessionSnapshot, SessionStore, SessionSummary,
    explicit_agent_dir, resolve_agent_dir, set_agent_dir_override,
};
pub use subagent_history::{
    MAX_SUBAGENT_HISTORY_ENTRIES, SubagentHistoryEntry, SubagentHistoryEvent, SubagentHistoryPage,
    SubagentNoticeLevel, SubagentToolCall, SubagentToolStatus,
};
pub use subagent_request::{
    ParsedSubagentInvocation, SubagentContext, SubagentExecutionMode, SubagentInvocation,
    SubagentTask, parse_subagent_invocation,
};
pub use subagent_runtime::{
    BackgroundSubagentKind, BackgroundSubagentMessageOutcome, BackgroundSubagentSnapshot,
    BackgroundSubagentStatus, MAX_ACTIVE_BACKGROUND_SUBAGENT_TASKS, MAX_BACKGROUND_SUBAGENT_TASKS,
    MAX_PARALLEL_SUBAGENTS, MAX_SUBAGENT_STEP_LOG, MAX_SUBAGENT_TASKS, SubagentControl,
    SubagentDeliveryState, SubagentExecutionResult, SubagentStepSnapshot, SubagentStepStatus,
    execute_subagent_invocation,
};
pub use subagent_workspace::REDIRECTING_GIT_VARIABLES;
pub use subagents::{
    AgentScope, BUILTIN_AGENT_IDS, ResolvedSubagentModel, SubagentDefinition, SubagentIsolation,
    SubagentModelSource, SubagentModels, SubagentRoleModel, available_subagents_prompt,
    available_subagents_prompt_with_origins, discover_agents, strip_subagent_catalog,
    validate_definition_isolation,
};
pub(crate) use team::{
    JoinedTeam, MAX_OPEN_MEMBERS, TeamMemberCreator, TeamMemberRequest, forget, memberships,
    workspace_team_key,
};
pub use team::{
    TeamMembership, TeamSession, TeamSessionHistory, TeamSessionStatus, TeamSnapshot, TeamTask,
};
pub use todo::{TodoItem, TodoState, TodoStatus};
pub use tool_command::{
    DesktopLaunch, LocalToolCommandExecutor, ToolCommandExecutor, ToolCommandFuture,
    ToolCommandOutput, ToolCommandOutputCallback, ToolCommandRequest, ToolCommandSessionSnapshot,
    ToolCommandSessionStart, ToolCommandSessionStatus,
};
pub use tool_fs::{
    EditorBuffers, LocalToolFileSystem, ToolDirectoryEntry, ToolFileSystem, ToolFileSystemFuture,
    ToolPath, ToolReadFile, ToolWalkEntry, ToolWalkResult, ToolWorkspace,
};
pub(crate) use tool_sampling::{ConstrainedSampling, StrictSampling, make_strict_json_schema};
pub use workflow::{WorkflowRunSnapshot, WorkflowRuns};

/// Environment variable holding the per-terminal secret for OSC 7577 resume
/// reporting. Child processes must never inherit it.
pub const OSC7577_TOKEN_ENV: &str = "OSC7577_TOKEN";

/// Lowercase 64-character hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};

    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// The most image source bytes one prompt carries over RPC, all images together.
pub const MAX_PROMPT_IMAGE_SOURCE_BYTES: usize = 16 * 1024 * 1024;

/// Parse bounded Pi-style RPC image content while retaining the original
/// source bytes until the active model's image limits are available.
pub fn parse_image_contents(values: &[Value]) -> Result<Vec<RawImageContent>> {
    const MAX_IMAGES: usize = 16;
    const MAX_SOURCE_BYTES: usize = MAX_PROMPT_IMAGE_SOURCE_BYTES;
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
        ClassifierApi::PiDecision => {
            classifier_radius::RadiusClassifier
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

/// Compress an in-memory cold payload using fast level-1 zstd framing.
pub fn compress_cold_payload(bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    zstd::bulk::compress(bytes, 1)
}

/// Decompress a cold payload previously encoded with [`compress_cold_payload`].
pub fn decompress_cold_payload(bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    zstd::stream::decode_all(bytes)
}

#[cfg(test)]
mod session_tests;
