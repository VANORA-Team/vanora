//! Session start configuration, runtime defaults, and the queue,
//! CodeMode, permission, and tool-scheduling policy types.

use super::*;

/// Whether a prompt should redirect generation or wait for current work to finish.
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
    /// Route script-callable tools through CodeMode and keep model-only controls available.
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ultracode_enabled: bool,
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
    /// Compaction fits this and the kept tail into a small window when it runs.
    #[serde(default = "default_compaction_reserve_tokens")]
    pub compaction_reserve_tokens: u64,
    /// Approximate recent-token tail retained after compaction.
    #[serde(default = "default_compaction_keep_recent_tokens")]
    pub compaction_keep_recent_tokens: u64,
}

pub(crate) const fn default_retry_max_retries() -> u32 {
    DEFAULT_RETRY_MAX_RETRIES
}

pub(crate) const fn default_retry_base_delay_ms() -> u64 {
    DEFAULT_RETRY_BASE_DELAY_MS
}

pub(crate) const fn default_retry_max_agent_delay_ms() -> u64 {
    DEFAULT_RETRY_MAX_AGENT_DELAY_MS
}

pub(crate) const fn default_compaction_reserve_tokens() -> u64 {
    DEFAULT_COMPACTION_RESERVE_TOKENS
}

pub(crate) const fn default_compaction_keep_recent_tokens() -> u64 {
    DEFAULT_COMPACTION_KEEP_RECENT_TOKENS
}

impl Default for SessionDefaults {
    fn default() -> Self {
        Self {
            steering_mode: QueueMode::OneAtATime,
            follow_up_mode: QueueMode::OneAtATime,
            auto_compaction_enabled: true,
            auto_retry_enabled: true,
            ultracode_enabled: false,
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

impl PermissionMode {
    /// Default for frontends starting a session on this host.
    pub const fn startup_default() -> Self {
        if crate::runtime::sandbox::OS_SANDBOX_DISABLED {
            Self::Allow
        } else {
            Self::Ask
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Ask => "ask",
            Self::ReadOnly => "read-only",
        }
    }
}

impl fmt::Display for PermissionMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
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
    /// Allow use of project-supplied resources from the selected workspace.
    pub workspace_trusted: bool,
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
    /// Permission preset. Expands into the sandbox mode, approval policy, and
    /// automatic-review flag. Explicit axis values override it.
    pub permission_preset: Option<crate::runtime::permissions::PermissionPreset>,
    /// Sandbox mode chosen independently of the preset.
    pub sandbox_mode: Option<crate::runtime::permissions::SandboxMode>,
    /// Approval policy chosen independently of the preset.
    pub approval_policy: Option<crate::runtime::permissions::ApprovalPolicy>,
    /// Route calls that leave the confinement to automatic review.
    pub auto_review: Option<bool>,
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
    /// The Project this session belongs to, when its opener named one. The
    /// session reaches every Project directory with its file tools and shell,
    /// and starts shell commands with the Project's environment variables.
    pub project: Option<crate::runtime::projects::Project>,
}

/// Run configuration and runtime defaults for starting a new conversation.
#[derive(Clone)]
pub struct SessionStartConfig {
    pub(crate) runtime: RunConfig,
    pub(crate) defaults: SessionDefaults,
    pub(crate) host_task_checkout: Option<HostTaskCheckout>,
}

/// Only the host task manager can designate a private snapshot. An
/// approved existing directory keeps the ordinary workspace protections.
#[derive(Clone)]
pub(crate) struct HostTaskCheckout {
    pub(crate) path: PathBuf,
    pub(crate) managed: bool,
}

impl SessionStartConfig {
    /// Bound project context discovery to the delegated task's checkout.
    pub fn with_host_task_checkout(mut self, checkout: impl Into<PathBuf>) -> Self {
        self.host_task_checkout = Some(HostTaskCheckout {
            path: checkout.into(),
            managed: false,
        });
        self
    }

    pub(crate) fn with_managed_host_checkout(mut self, checkout: &std::path::Path) -> Self {
        self.host_task_checkout = Some(HostTaskCheckout {
            path: checkout.to_owned(),
            managed: true,
        });
        self
    }
}

/// The model ID reserved for a Core that is waiting for its first provider.
pub const SIGNED_OUT_MODEL_ID: &str = "no-model";
const SIGNED_OUT_PROVIDER_ID: &str = "anthropic";

/// Build an unconfigured session using a provider client that permits an empty key.
pub fn signed_out_placeholder_model() -> anyhow::Result<(ProviderKind, String)> {
    Ok((
        SIGNED_OUT_PROVIDER_ID.parse()?,
        SIGNED_OUT_MODEL_ID.to_owned(),
    ))
}

/// Identify a session that can administer credentials before it has a model.
pub fn is_signed_out_model(provider: &str, model: &str) -> bool {
    provider == SIGNED_OUT_PROVIDER_ID && model == SIGNED_OUT_MODEL_ID
}

/// Prefer the host's configured default when it is available with current authentication.
pub fn select_host_chat_model<'a>(
    providers: &'a [crate::runtime::ConfiguredProviderModels],
    settings: &crate::runtime::VanoraSettings,
) -> Option<(
    &'a crate::runtime::ConfiguredProviderModels,
    &'a crate::runtime::ModelRecord,
)> {
    let find = |provider_id: &str, model_id: &str| {
        let provider = providers
            .iter()
            .find(|entry| entry.provider.id() == provider_id)?;
        let model = provider.models.iter().find(|model| model.id == model_id)?;
        Some((provider, model))
    };
    let preferred = settings.default_model.as_deref().and_then(|value| {
        // The picker saves a qualified value. Separate settings can also name a model
        // whose own ID contains slashes, so keep the original ID for that lookup.
        if let Some((provider, model)) = value.split_once('/')
            && let Some(selected) = find(provider, model)
        {
            return Some(selected);
        }
        if let Some(provider) = settings.default_provider.as_deref() {
            return find(provider, value);
        }
        let (provider, _) = crate::runtime::select_configured_chat_model(providers)?;
        find(provider.provider.id(), value)
    });
    preferred.or_else(|| crate::runtime::select_configured_chat_model(providers))
}

impl RunConfig {
    /// Resolve a saved preference for a new session, retaining the startup configuration
    /// if the preferred model is no longer available or does not match the requested API.
    pub async fn with_preferred_model(self, provider: &str, model: &str) -> anyhow::Result<Self> {
        if self.provider.id() == provider && self.model == model {
            return Ok(self);
        }
        let selection = crate::runtime::PersistedModelSelection {
            provider: provider.to_owned(),
            model_id: model.to_owned(),
            api: None,
            from_model_change: false,
        };
        match crate::runtime::run_config_for_selection(&self, selection, false).await {
            Ok(config) if self.api.is_none() || self.api == config.api => Ok(config),
            Ok(_) => Ok(self),
            Err(error) if error.is::<crate::runtime::model_selection::UnavailableModel>() => {
                Ok(self)
            }
            Err(error) => Err(error),
        }
    }

    /// Resolve an authenticated startup model for a host originally started without credentials.
    /// A host that still has no usable provider can continue accepting credential administration.
    pub async fn select_model_after_sign_in(
        &mut self,
        settings: &crate::runtime::VanoraSettings,
    ) -> anyhow::Result<bool> {
        let model_config = crate::runtime::ModelConfig::load_default_shared()?;
        let providers = crate::runtime::configured_chat_models_with_config(
            None,
            None,
            None,
            None,
            Some(&model_config),
        )
        .await?;
        let Some((provider, model)) = select_host_chat_model(&providers, settings) else {
            return Ok(false);
        };
        let auth = crate::runtime::apply_configured_model_auth(
            &provider.provider,
            &model.id,
            provider.auth.clone(),
        )
        .await?;
        self.provider = provider.provider.clone();
        self.model = model.id.clone();
        self.api_key = auth.api_key;
        self.base_url = auth.base_url;
        self.google_cloud_project = None;
        self.google_cloud_location = None;
        self.request_options = crate::runtime::model_selection::merge_provider_request_options(
            &self.request_options,
            auth.request_options,
        );
        Ok(true)
    }

    /// Refresh stored, environment, and model-configured authentication for a new worker.
    /// Callers' explicit endpoint and credential overrides take precedence.
    ///
    /// A sign-in that has ended and a provider that cannot be reached do not
    /// keep a conversation from opening: it can be read without them, and
    /// `/login` needs one. The first request refreshes again and reports why
    /// that fails.
    pub async fn refresh_provider_auth(&mut self) -> anyhow::Result<()> {
        let model_config = crate::runtime::ModelConfig::load_default_shared()?;
        let provider = model_config
            .provider_kind(self.provider.id())?
            .unwrap_or_else(|| self.provider.clone());
        let refreshed = crate::runtime::resolve_provider_auth(
            provider.clone(),
            self.api_key_override.clone(),
            self.base_url_override.as_deref(),
            true,
        )
        .await;
        let auth = match refreshed {
            Ok(auth) => auth,
            Err(error) => {
                let stored = crate::runtime::check_provider_auth(
                    provider.clone(),
                    self.api_key_override.clone(),
                    self.base_url_override.as_deref(),
                    true,
                )
                .await;
                match stored {
                    Ok(auth) if auth.configured => {
                        log::warn!("vanora: {error:#}");
                        auth
                    }
                    _ => return Err(error),
                }
            }
        };
        let auth =
            crate::runtime::apply_configured_model_auth(&provider, &self.model, auth).await?;
        self.provider = provider;
        self.api_key = auth.api_key;
        self.base_url = self.base_url_override.clone().or(auth.base_url);
        self.request_options = crate::runtime::model_selection::merge_provider_request_options(
            &self.request_options,
            auth.request_options,
        );
        Ok(())
    }

    /// Configure the queue policies and automatic behaviors of a new session.
    pub fn with_session_defaults(self, defaults: SessionDefaults) -> SessionStartConfig {
        SessionStartConfig {
            runtime: self,
            defaults,
            host_task_checkout: None,
        }
    }
}

impl From<RunConfig> for SessionStartConfig {
    fn from(runtime: RunConfig) -> Self {
        runtime.with_session_defaults(SessionDefaults::default())
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct RuntimeProviderOverrides {
    pub(crate) api_key: Option<String>,
    pub(crate) base_url: Option<String>,
    pub(crate) google_cloud_project: Option<String>,
    pub(crate) google_cloud_location: Option<String>,
}

impl From<&RunConfig> for RuntimeProviderOverrides {
    fn from(config: &RunConfig) -> Self {
        Self {
            api_key: config.api_key_override.clone(),
            base_url: config.base_url_override.clone(),
            google_cloud_project: config.google_cloud_project.clone(),
            google_cloud_location: config.google_cloud_location.clone(),
        }
    }
}

/// How finished and stuck subagents are followed up, from `subagents`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubagentLifecycle {
    /// Remind the parent once of delivered changes it has not settled before
    /// it becomes idle.
    pub prompt_integration: bool,
    /// Minutes without progress after which the parent is told that a
    /// background agent may be stuck. Zero disables the notice.
    pub stall_notice_minutes: u64,
    /// Days that settled changes keep their patch, and unfinished ones their
    /// worktree.
    pub retention_days: u64,
}

impl Default for SubagentLifecycle {
    fn default() -> Self {
        Self {
            prompt_integration: true,
            stall_notice_minutes: 10,
            retention_days: 14,
        }
    }
}

impl SubagentLifecycle {
    pub(crate) fn stall_notice(self) -> Option<std::time::Duration> {
        (self.stall_notice_minutes > 0)
            .then(|| std::time::Duration::from_secs(self.stall_notice_minutes.saturating_mul(60)))
    }

    pub(crate) fn retention(self) -> std::time::Duration {
        std::time::Duration::from_secs(self.retention_days.saturating_mul(24 * 60 * 60))
    }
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
    pub plugin_subagent_paths: Vec<PathBuf>,
    pub subagent_models: SubagentModels,
    /// Conversation snapshot owned by the tool batch that launched a forked child.
    pub fork_messages: Option<std::sync::Arc<[crate::runtime::model::Message]>>,
    pub request_options: ProviderRequestOptions,
    pub provider_overrides: HashMap<String, RuntimeProviderOverrides>,
    pub codemode_mode: CodeModeMode,
    pub codemode_inline_budget: Option<usize>,
    pub tool_execution_mode: ToolExecutionMode,
    pub system_prompt: String,
    /// The background workflow or code-mode cell whose script delegates with
    /// this configuration, recorded with the runs it starts so frontends can
    /// show them under it.
    pub origin: Option<String>,
    /// The session's place in a team, which the agent loop marks working and the team tools
    /// join; a configuration built without a session belongs to no team.
    pub team: crate::runtime::team::TeamMembership,
    pub lifecycle: SubagentLifecycle,
    /// Connected MCP servers inherited from the parent session so general-purpose
    /// and MCP-enabled subagents can invoke MCP tools and resources.
    pub mcp: Option<crate::runtime::mcp::McpClientManager>,
    /// Desktop automation control handle inherited from the parent session.
    pub computer_use: Option<crate::runtime::ComputerUseControl>,
}

impl SubagentConfig {
    pub(crate) fn from_run_config(config: &RunConfig) -> Self {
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
            agent_project_dir: if config.workspace_trusted {
                config.agent_project_dir.clone()
            } else {
                PathBuf::new()
            },
            plugin_subagent_paths: Vec::new(),
            subagent_models: SubagentModels::default(),
            fork_messages: None,
            request_options: config.request_options.clone(),
            provider_overrides: HashMap::new(),
            codemode_mode: CodeModeMode::On,
            codemode_inline_budget: None,
            tool_execution_mode: config.tool_execution_mode,
            system_prompt: agent::DEFAULT_SYSTEM_PROMPT.to_owned(),
            origin: None,
            team: crate::runtime::team::TeamMembership::default(),
            lifecycle: SubagentLifecycle::default(),
            mcp: None,
            computer_use: None,
        }
    }

    /// The directory, in the user's Vanora data, that holds the worktrees and
    /// delivery records of isolated agents.
    pub(crate) fn worktree_directory(&self) -> Option<PathBuf> {
        Some(self.agent_user_dir.parent()?.join("subagent-worktrees"))
    }

    pub(crate) fn resolve_subagent_model(
        &self,
        definition: &SubagentDefinition,
    ) -> ResolvedSubagentModel {
        self.subagent_models
            .resolve(&definition.id, definition.model.as_deref(), &self.model)
    }

    /// The model identity that a normal launch of `definition` will actually use.
    pub(crate) fn resolved_subagent_model_identity(
        &self,
        definition: &SubagentDefinition,
    ) -> Result<(
        crate::protocol::ResolvedSubagentModelInfo,
        String,
        Option<String>,
    )> {
        let resolved = self.resolve_subagent_model(definition);
        let (provider, model) = self.subagent_model_selection(&resolved)?;
        let fell_back = match provider {
            Some(provider) => {
                resolved.model != format!("{provider}/{model}") && resolved.model != model
            }
            None => {
                resolved.model != model
                    && resolved.model != format!("{}/{}", self.provider.id(), model)
            }
        };
        let provider = provider
            .map(str::to_owned)
            .unwrap_or_else(|| self.provider.id().to_owned());
        let fallback = fell_back.then(|| "model_unavailable".to_owned());
        let source = if fell_back {
            SubagentModelSource::Parent.label().to_owned()
        } else {
            resolved.source.label().to_owned()
        };
        Ok((
            crate::protocol::ResolvedSubagentModelInfo {
                provider,
                model_id: model.to_owned(),
            },
            source,
            fallback,
        ))
    }

    /// The model label shown in tool results and run records for the client
    /// that a normal launch of `definition` will actually create.
    pub(crate) fn resolved_subagent_model_display(
        &self,
        definition: &SubagentDefinition,
    ) -> Result<(String, String)> {
        let (identity, source, _) = self.resolved_subagent_model_identity(definition)?;
        let model = if identity.provider == self.provider.id() {
            identity.model_id
        } else {
            format!("{}/{}", identity.provider, identity.model_id)
        };
        Ok((model, source))
    }

    fn subagent_model_selection<'a>(
        &'a self,
        resolved: &'a ResolvedSubagentModel,
    ) -> Result<(Option<&'a str>, &'a str)> {
        let selector = resolved.model.as_str();
        let configured = self
            .provider
            .configured_runtime()
            .is_some_and(|runtime| runtime.models.iter().any(|model| model.id == selector));
        // Some providers already use slash-containing IDs in their own catalog.
        if configured
            || selector == self.model
            || crate::runtime::model_catalog::find_model(self.provider.id(), selector).is_some()
        {
            return Ok((None, selector));
        }
        if let Some((provider, model)) = selector.split_once('/') {
            if provider == self.provider.id() && model == self.model {
                return Ok((None, model));
            }
            if crate::runtime::model_selection::model_record_for_identity(provider, model)?
                .is_some()
            {
                return Ok((Some(provider), model));
            }
        }
        // The model identifier is external data: a saved role or definition
        // model can be gone from the catalog by the time it is used. Continue
        // with the session's current model instead of failing the dispatch.
        log::warn!(
            "subagent model {} ({}) is no longer available; using the session model {}",
            resolved.model,
            resolved.source.label(),
            self.model
        );
        Ok((None, &self.model))
    }

    pub(crate) fn validate_subagent_model(&self, resolved: &ResolvedSubagentModel) -> Result<()> {
        let (provider, model) = self.subagent_model_selection(resolved)?;
        if provider.is_none() {
            self.provider_client(Some(model))?;
        }
        Ok(())
    }

    pub(crate) async fn subagent_client(
        &self,
        resolved: &ResolvedSubagentModel,
    ) -> Result<(provider::ProviderClient, Option<Box<Self>>)> {
        let (provider, model) = self.subagent_model_selection(resolved)?;
        if let Some(provider) = provider {
            let prepared = crate::runtime::model_selection::prepare_model_switch(
                provider,
                model,
                &self.request_options,
                ThinkingSelection::Unspecified,
                &self.provider_overrides,
                self,
                provider == self.provider.id(),
            )
            .await?;
            return Ok((
                prepared.provider_client,
                Some(Box::new(prepared.subagent_config)),
            ));
        }
        Ok((self.provider_client(Some(model))?, None))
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

pub(crate) fn legacy_permission_preset(mode: PermissionMode) -> PermissionPreset {
    match mode {
        PermissionMode::Allow => PermissionPreset::FullAccess,
        PermissionMode::Ask => PermissionPreset::AskForApproval,
        PermissionMode::ReadOnly => PermissionPreset::ReadOnly,
    }
}

/// Expand a run configuration into the session's permission axes.
///
/// The preset supplies the bundle and the explicit `sandbox_mode`,
/// `approval_policy`, and `auto_review` values override it, so an axis chosen
/// without a preset survives in every runtime built from the same config.
pub(crate) fn permission_axes_for_config(
    config: &RunConfig,
) -> crate::runtime::permissions::PermissionAxes {
    let preset = match config.permission_preset {
        Some(preset) => preset,
        None => legacy_permission_preset(config.permission_mode),
    };
    let mut axes = preset.axes();
    if let Some(sandbox_mode) = config.sandbox_mode {
        axes.sandbox_mode = sandbox_mode;
    }
    if let Some(approval_policy) = config.approval_policy {
        axes.approval = approval_policy;
    }
    if let Some(auto_review) = config.auto_review {
        axes.auto_review = auto_review;
    }
    axes.for_host()
}
