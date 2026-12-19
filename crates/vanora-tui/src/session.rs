//! Session settings and modes, worker parameters, config directories, project trust,
//! and the startup model selection.

use super::*;
use tokio::io::AsyncReadExt;
use vanora_core::protocol::MAX_SESSION_IMPORT_BYTES;
use vanora_core::runtime::ImageContent;

pub(crate) fn load_local_mcp_config(
    workspace: &Path,
    trusted: bool,
    plugins: &PluginManager,
) -> Result<vanora_core::runtime::McpConfig> {
    let mut mcp = if trusted {
        vanora_core::runtime::McpConfig::load_for_project(workspace)?
    } else {
        vanora_core::runtime::McpConfig::load_default()?
    };
    for (plugin, path) in plugins.mcp_paths() {
        match vanora_core::runtime::McpConfig::load_from_path(&path) {
            Ok(plugin_mcp) => {
                for (name, server) in plugin_mcp.servers {
                    mcp.servers.insert(format!("{plugin}__{name}"), server);
                }
            }
            Err(error) => eprintln!(
                "vanora-tui: plugin {plugin} MCP config {}: {error:#}",
                path.display()
            ),
        }
    }
    Ok(mcp)
}

#[derive(Clone)]
pub(crate) struct SessionSettings {
    pub(crate) workspace_trusted: bool,
    pub(crate) plugins: Arc<PluginManager>,
    pub(crate) provider: ProviderKind,
    pub(crate) api: Option<ProviderApi>,
    pub(crate) model: String,
    pub(crate) api_key: String,
    pub(crate) api_key_override: Option<String>,
    pub(crate) base_url_override: Option<String>,
    pub(crate) request_options: ProviderRequestOptions,
    /// Only an explicit `--thinking` applies across new tabs. Each tab resolves its own defaults.
    pub(crate) thinking_selection: ThinkingSelection,
    pub(crate) base_url: Option<String>,
    pub(crate) google_cloud_project: Option<String>,
    pub(crate) google_cloud_location: Option<String>,
    pub(crate) tool_dir: PathBuf,
    pub(crate) agent_user_dir: PathBuf,
    pub(crate) agent_project_dir: PathBuf,
    /// Additional skill paths from settings.
    pub(crate) settings_skill_paths: Vec<PathBuf>,
    /// Additional prompt-template paths from settings.
    pub(crate) settings_prompt_paths: Vec<PathBuf>,
    pub(crate) store: vanora_core::runtime::SessionStore,
    pub(crate) permission_mode: Option<PermissionModeArg>,
    pub(crate) permission_preset: Option<vanora_core::runtime::permissions::PermissionPreset>,
    pub(crate) sandbox_mode: Option<vanora_core::runtime::permissions::SandboxMode>,
    pub(crate) approval_policy: Option<vanora_core::runtime::permissions::ApprovalPolicy>,
    pub(crate) auto_review: Option<bool>,
    pub(crate) mcp: vanora_core::runtime::McpConfig,
    pub(crate) prompt_templates: Arc<PromptTemplates>,
    pub(crate) skills: Arc<SkillCatalog>,
    pub(crate) scoped_models: Vec<vanora_core::runtime::ScopedModel>,
    pub(crate) task_completion_notification_mode: TaskCompletionNotificationMode,
    pub(crate) settings: Arc<VanoraSettings>,
}

impl SessionSettings {
    pub(crate) fn compaction_threshold_path(&self) -> Option<PathBuf> {
        if self.workspace_trusted && self.settings.compaction_trigger_percent_from_project {
            return Some(self.tool_dir.join(".vanora/settings.json"));
        }
        Some(self.agent_user_dir.parent()?.join("settings.json"))
    }

    pub(crate) fn run_config(&self) -> RunConfig {
        let preferences = preferences::current();
        RunConfig {
            provider: self.provider.clone(),
            api: self.api,
            model: self.model.clone(),
            api_key: self.api_key.clone(),
            api_key_override: self.api_key_override.clone(),
            base_url_override: self.base_url_override.clone(),
            base_url: self.base_url.clone(),
            google_cloud_project: self.google_cloud_project.clone(),
            google_cloud_location: self.google_cloud_location.clone(),
            tool_dir: self.tool_dir.clone(),
            workspace_trusted: self.workspace_trusted,
            no_context_files: false,
            system_prompt: None,
            append_system_prompt: Vec::new(),
            agent_user_dir: self.agent_user_dir.clone(),
            agent_project_dir: self.agent_project_dir.clone(),
            request_options: self.request_options.clone(),
            thinking_selection: self.thinking_selection,
            permission_mode: self
                .permission_mode
                .map_or_else(PermissionMode::startup_default, Into::into),
            // Even an explicit --permission-mode ask must override a saved full-access default.
            permission_preset: self.permission_preset.or(preferences
                .default_permissions
                .filter(|_| self.permission_mode.is_none())),
            sandbox_mode: self.sandbox_mode,
            approval_policy: self.approval_policy,
            auto_review: self.auto_review,
            tool_execution_mode: ToolExecutionMode::Parallel,
            mcp: self.mcp.clone(),
            scoped_models: self.scoped_models.clone(),
            auto_resize_images: preferences.auto_resize_images,
        }
    }

    pub(crate) fn create_session(&self, mut config: RunConfig) -> Result<AgentSession> {
        if config.thinking_selection == ThinkingSelection::Unspecified
            && let Some(level) = self
                .settings
                .default_thinking_selection_for_model(config.provider.id(), &config.model)
        {
            config.thinking_selection = level;
        }
        let defaults = self
            .settings
            .session_defaults_for_model(config.provider.id(), &config.model);
        let mut session =
            AgentSession::create(config.with_session_defaults(defaults), self.store.clone())?;
        session.set_settings(Arc::clone(&self.settings));
        session.set_plugins(Arc::clone(&self.plugins));
        session.set_prompt_templates(Arc::clone(&self.prompt_templates));
        session.set_skill_catalog(Arc::clone(&self.skills));
        Ok(session)
    }
}

#[derive(Clone)]
pub(crate) enum SessionMode {
    Local(Box<LocalSessionMode>),
    Remote(Box<RemoteSessionMode>),
}

#[derive(Clone)]
pub(crate) struct LocalSessionMode {
    pub(crate) settings: SessionSettings,
    pub(crate) provider: ProviderKind,
    pub(crate) api: Option<ProviderApi>,
    pub(crate) model: String,
    pub(crate) model_autocomplete_items: Vec<PromptAutocompleteItem>,
    pub(crate) thinking_autocomplete_items: Vec<PromptAutocompleteItem>,
    pub(crate) scoped_model_options: Vec<ScopedModelOption>,
    pub(crate) keymap: keymap::KeymapCell,
    /// Whether `settings` holds the signed-out placeholder from startup.
    pub(crate) signed_out: bool,
    pub(crate) explicit_model: bool,
    pub(crate) explicit_provider: bool,
    pub(crate) cli_plugins: Option<Vec<PathBuf>>,
    pub(crate) closing_sessions: Arc<ClosingLocalSessions>,
    pub(crate) pending_sessions: Arc<PendingLocalSessions>,
}

/// A detached local worker can still persist until its shutdown finishes.
#[derive(Default)]
pub(crate) struct ClosingLocalSessions(Mutex<HashMap<SessionId, JoinHandle<Result<()>>>>);

impl ClosingLocalSessions {
    pub(crate) fn track(&self, id: SessionId, worker: JoinHandle<Result<()>>) {
        let mut workers = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        workers.retain(|_, worker| !worker.is_finished());
        workers.insert(id, worker);
    }

    pub(crate) fn check(&self, id: SessionId) -> Result<()> {
        let mut workers = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        workers.retain(|_, worker| !worker.is_finished());
        if workers.contains_key(&id) {
            bail!("the previous tab is still closing. Try again after its worker stops");
        }
        Ok(())
    }
}

/// A task opening a session keeps its reservation until the UI handles the result.
#[derive(Default)]
pub(crate) struct PendingLocalSessions(Mutex<Vec<std::sync::Weak<SessionResumeTarget>>>);

impl PendingLocalSessions {
    fn reserve(&self, target: SessionResumeTarget) -> Arc<SessionResumeTarget> {
        let target = Arc::new(target);
        let mut pending = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending.retain(|entry| entry.strong_count() > 0);
        pending.push(Arc::downgrade(&target));
        target
    }

    fn contains(&self, id: SessionId) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .any(|target| match target.as_ref() {
                SessionResumeTarget::Id(target_id) => *target_id == id,
                SessionResumeTarget::Prefix(prefix) => id.to_string().starts_with(prefix),
            })
    }
}

#[derive(Clone, Default)]
pub(crate) struct RemoteModelCatalog {
    pub(crate) items: Vec<PromptAutocompleteItem>,
    pub(crate) scoped_options: Vec<ScopedModelOption>,
}

#[derive(Clone)]
pub(crate) struct RemoteSessionMode {
    pub(crate) host: Option<Arc<str>>,
    pub(crate) peer: RemotePeer,
    pub(crate) access: RemoteAccess,
    pub(crate) model_catalog: Arc<std::sync::Mutex<Arc<RemoteModelCatalog>>>,
    pub(crate) keymap: keymap::KeymapCell,
}

pub(crate) enum RemoteTabTarget {
    New,
    Resume {
        target: SessionResumeTarget,
        anchor: Option<EntryId>,
    },
    Import(PathBuf),
    Branch(SessionId, BranchPoint),
}

async fn read_session_import(path: &Path) -> Result<Vec<u8>> {
    let metadata = tokio::fs::metadata(path)
        .await
        .with_context(|| format!("read session export {}", path.display()))?;
    anyhow::ensure!(metadata.is_file(), "session export must be a regular file");
    let limit = MAX_SESSION_IMPORT_BYTES as u64;
    anyhow::ensure!(
        metadata.len() <= limit,
        "session export exceeds the {limit}-byte import limit"
    );

    let file = tokio::fs::File::open(path)
        .await
        .with_context(|| format!("open session export {}", path.display()))?;
    let mut jsonl = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut jsonl)
        .await
        .with_context(|| format!("read session export {}", path.display()))?;
    anyhow::ensure!(
        jsonl.len() <= MAX_SESSION_IMPORT_BYTES,
        "session export exceeds the {limit}-byte import limit"
    );
    Ok(jsonl)
}

impl RemoteSessionMode {
    pub(crate) async fn connect(
        peer: RemotePeer,
        host: Option<Arc<str>>,
        keymap: keymap::KeymapCell,
    ) -> Result<Self> {
        let access = peer.access().await?;
        let peer = if access.session_id().is_none() {
            peer.with_host_coordination()
        } else {
            peer
        };
        let model_catalog = if !access.is_view_only()
            && let Ok(Ok(models)) = time::timeout(Duration::from_secs(5), peer.list_models()).await
        {
            remote_model_catalog(models)
        } else {
            RemoteModelCatalog::default()
        };
        Ok(Self {
            host,
            peer,
            access,
            model_catalog: Arc::new(std::sync::Mutex::new(Arc::new(model_catalog))),
            keymap,
        })
    }

    pub(crate) async fn open_tab(
        &self,
        id: usize,
        session_id: &str,
        event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
    ) -> Result<Tab> {
        let workspace = self.workspace_for_session(session_id).await?;
        let connection = self
            .peer
            .connect_session_with_subagents(session_id, None)
            .await?;
        Ok(Tab::new_remote(
            id, connection, self, workspace, None, event_tx,
        ))
    }

    pub(crate) async fn workspace_for_session(
        &self,
        id: &str,
    ) -> Result<Option<vanora_core::protocol::workspace::WorkspaceTrustStatus>> {
        if self.access.session_id().is_some() {
            return Ok(None);
        }
        match self.peer.session_workspace(id).await {
            Ok(workspace) => Ok(Some(workspace)),
            // An older Core can still open sessions through its original routes.
            Err(error)
                if error
                    .downcast_ref::<vanora_core::remote::RemoteServerHttpError>()
                    .is_some_and(|error| error.status() == 404) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    async fn new_session_id(&self, workspace: Option<&str>) -> Result<String> {
        match (self.access.session_id(), workspace) {
            (Some(id), _) => Ok(id.to_owned()),
            (None, Some(workspace)) => self.peer.create_workspace_session(workspace).await,
            (None, None) => self.peer.create_session().await,
        }
    }

    pub(crate) fn request_tab(
        &self,
        target: RemoteTabTarget,
        requester: &Tab,
        next_tab_id: &mut usize,
        event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    ) {
        let id = *next_tab_id;
        *next_tab_id += 1;
        let workspace = requester.remote_workspace.clone();
        let requester = requester.id;
        let remote = self.clone();
        let event_tx = event_tx.clone();
        tokio::spawn(async move {
            let planned = async {
                let mut prefill = None;
                let mut history_anchor = None;
                let importing = matches!(&target, RemoteTabTarget::Import(_));
                let session_id = match target {
                    RemoteTabTarget::New => remote.new_session_id(workspace.as_deref()).await?,
                    RemoteTabTarget::Import(path) => {
                        let jsonl = read_session_import(&path).await?;
                        remote.peer.import_session_jsonl(jsonl).await?
                    }
                    RemoteTabTarget::Branch(id, point) => {
                        let entry = match point {
                            BranchPoint::Current => None,
                            BranchPoint::Before(entry) => Some(entry.to_string()),
                        };
                        let fork = remote
                            .peer
                            .fork_session(&id.to_string(), entry.as_deref(), None)
                            .await?;
                        let images = fork
                            .selected_images
                            .into_iter()
                            .map(serde_json::from_value::<ImageContent>)
                            .collect::<std::result::Result<Vec<_>, _>>()?;
                        prefill = Some(BranchPrefill::new(fork.selected_text, images)?);
                        fork.session_id
                    }
                    RemoteTabTarget::Resume { target, anchor } => {
                        history_anchor = anchor;
                        match target {
                            SessionResumeTarget::Id(id) => id.to_string(),
                            SessionResumeTarget::Prefix(prefix) => {
                                let ids = match workspace.as_deref() {
                                    Some(path) => remote
                                        .peer
                                        .list_workspace_sessions(path)
                                        .await?
                                        .into_iter()
                                        .map(|item| item.session_id)
                                        .collect(),
                                    None => remote.peer.list_sessions().await?,
                                };
                                resolve_session_prefix(
                                    &prefix,
                                    ids.iter().filter_map(|id| id.parse().ok()),
                                )?
                                .to_string()
                            }
                        }
                    }
                };
                let workspace = remote.workspace_for_session(&session_id).await?;
                Ok::<_, anyhow::Error>(PendingRemoteTab {
                    id,
                    remote,
                    session_id,
                    workspace,
                    prefill,
                    history_anchor,
                    importing,
                })
            }
            .await;
            match planned {
                Ok(plan)
                    if plan
                        .workspace
                        .as_ref()
                        .is_some_and(|workspace| workspace.trusted.is_none()) =>
                {
                    let _ = event_tx
                        .send((requester, UiEvent::RemoteTabWorkspaceReview(Box::new(plan))));
                }
                Ok(plan) => {
                    send_remote_tab_result(&event_tx, requester, plan.attach(None).await);
                }
                Err(error) => send_remote_tab_result(&event_tx, requester, Err(error)),
            }
        });
    }
}

pub(crate) struct PendingRemoteTab {
    id: usize,
    remote: RemoteSessionMode,
    session_id: String,
    workspace: Option<vanora_core::protocol::workspace::WorkspaceTrustStatus>,
    prefill: Option<BranchPrefill>,
    history_anchor: Option<EntryId>,
    importing: bool,
}

impl PendingRemoteTab {
    #[cfg(test)]
    pub(crate) fn for_test(path: &str) -> Self {
        Self {
            id: 1,
            remote: RemoteSessionMode {
                host: Some(Arc::from("build-host")),
                peer: RemotePeer::new("http://127.0.0.1:1", "tok").unwrap(),
                access: RemoteAccess::Owner,
                model_catalog: Arc::new(std::sync::Mutex::new(Arc::new(
                    RemoteModelCatalog::default(),
                ))),
                keymap: keymap::KeymapCell::default(),
            },
            session_id: SessionId::new().to_string(),
            workspace: Some(vanora_core::protocol::workspace::WorkspaceTrustStatus {
                path: path.to_owned(),
                trusted: None,
            }),
            prefill: None,
            history_anchor: None,
            importing: false,
        }
    }

    pub(crate) fn workspace_review(&self) -> Option<(Option<Arc<str>>, &str)> {
        let workspace = self.workspace.as_ref()?;
        Some((self.remote.host.clone(), &workspace.path))
    }

    pub(crate) fn confirm(
        self,
        trusted: bool,
        requester: usize,
        event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
    ) {
        tokio::spawn(async move {
            send_remote_tab_result(&event_tx, requester, self.attach(Some(trusted)).await);
        });
    }

    async fn attach(mut self, decision: Option<bool>) -> Result<ConnectedRemoteTab> {
        if let Some(trusted) = decision
            && let Some(workspace) = self.workspace.as_mut()
        {
            *workspace = self
                .remote
                .peer
                .set_host_workspace_trust(&workspace.path, trusted)
                .await?;
        }
        let connection = self
            .remote
            .peer
            .connect_session_with_subagents(&self.session_id, None)
            .await;
        let connection = if self.importing {
            connection
                .with_context(|| format!("Session {} was imported and saved", self.session_id))
        } else {
            connection
        }?;
        Ok(ConnectedRemoteTab {
            id: self.id,
            remote: self.remote,
            connection,
            workspace: self.workspace,
            prefill: self.prefill,
            history_anchor: self.history_anchor,
            managed_task_id: None,
        })
    }
}

fn send_remote_tab_result(
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    requester: usize,
    result: Result<ConnectedRemoteTab>,
) {
    let _ = event_tx.send((
        requester,
        UiEvent::RemoteTabReady {
            result: Box::new(result.map_err(|error| format!("{error:#}"))),
        },
    ));
}

pub(crate) struct ConnectedRemoteTab {
    pub(crate) id: usize,
    pub(crate) remote: RemoteSessionMode,
    pub(crate) connection: RemoteSessionConnection,
    pub(crate) workspace: Option<vanora_core::protocol::workspace::WorkspaceTrustStatus>,
    pub(crate) prefill: Option<BranchPrefill>,
    pub(crate) history_anchor: Option<EntryId>,
    pub(crate) managed_task_id: Option<String>,
}

pub(crate) struct BranchPrefill {
    text: Option<String>,
    images: Vec<RawImageContent>,
}

impl BranchPrefill {
    fn new(text: Option<String>, images: Vec<ImageContent>) -> Result<Self> {
        let images = images
            .into_iter()
            .map(|image| {
                let bytes = STANDARD
                    .decode(image.data)
                    .context("decode forked prompt image")?;
                RawImageContent::from_image_bytes(&bytes)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { text, images })
    }

    pub(crate) fn install(self, app: &mut App) {
        if let Some(text) = self.text {
            app.set_prompt(text);
        }
        app.pending_images = self.images;
    }
}

pub(crate) struct LoadedLocalSession {
    pub(crate) session: AgentSession,
    pub(crate) settings: SessionSettings,
    pub(crate) transcript: Transcript,
    /// Where the entry the resume was asked to land on starts in `transcript`'s text, when it is
    /// on the branch the session resumes.
    pub(crate) anchor_at: Option<usize>,
    pub(crate) prompts: Vec<String>,
    pub(crate) provider: ProviderKind,
    pub(crate) api: Option<ProviderApi>,
    pub(crate) model: String,
    /// The current model substituted for one the session recorded when it was
    /// no longer in the catalog, as `(requested, resolved)`.
    pub(crate) model_substitution: Option<(String, String)>,
}

impl LocalSessionMode {
    async fn settings_for_workspace(&self, workspace: &Path) -> Result<SessionSettings> {
        use vanora_core::runtime::{
            workspace_resources::WorkspaceResourceOptions, workspace_trust::WorkspaceTrustStore,
        };
        let config_dir = self
            .settings
            .agent_user_dir
            .parent()
            .context("missing Vanora user configuration directory")?;
        let trust = WorkspaceTrustStore::new(config_dir).status(workspace)?;
        let mut settings = self.settings.clone();
        let trusted = trust.allows_project_resources();
        if trust.workspace == settings.tool_dir && trusted == settings.workspace_trusted {
            // Both the global and per-model pickers can save defaults while this TUI is open.
            let current = if trusted {
                VanoraSettings::read_for_workspace(&trust.workspace, config_dir)
            } else {
                VanoraSettings::read_for_user(config_dir)
            };
            let defaults = Arc::make_mut(&mut settings.settings);
            defaults.default_provider = current.default_provider;
            defaults.default_model = current.default_model;
            defaults.default_thinking_level = current.default_thinking_level;
            defaults.model_thinking_levels = current.model_thinking_levels;
            settings.mcp = load_local_mcp_config(&settings.tool_dir, trusted, &settings.plugins)?;
            return Ok(settings);
        }
        let mut options = WorkspaceResourceOptions::new(config_dir.to_path_buf());
        options.cli_plugins = self.cli_plugins.clone();
        let resources = options.load_with_trust(&trust.workspace, trusted).await?;
        settings.settings_prompt_paths = resources.prompt_paths.clone();
        settings.settings_skill_paths = resources.skill_paths.clone();
        settings.tool_dir = trust.workspace;
        settings.workspace_trusted = trusted;
        settings.agent_project_dir = settings.tool_dir.join(".vanora/agents");
        settings.task_completion_notification_mode =
            resources.settings.task_completion_notification_mode;
        settings.settings = Arc::clone(&resources.settings);
        settings.prompt_templates = Arc::clone(&resources.prompt_templates);
        settings.skills = Arc::clone(&resources.skills);
        settings.plugins = Arc::clone(resources.plugins());
        settings.mcp = resources.mcp;
        Ok(settings)
    }

    pub(crate) fn delete_session(&self, tabs: &[Tab], id: SessionId) -> Result<()> {
        if existing_local_tab(tabs, Some(id)).is_some() {
            bail!("close the session's tab before deleting it");
        }
        self.closing_sessions.check(id)?;
        if self.pending_sessions.contains(id) {
            bail!("the session is still opening");
        }
        self.settings.store.delete_session(id)?;
        Ok(())
    }

    async fn resume_snapshot(
        &self,
        snapshot: vanora_core::runtime::SessionSnapshot,
        new_branch: bool,
        anchor: Option<EntryId>,
    ) -> Result<LoadedLocalSession> {
        let workspace = vanora_core::runtime::session_working_directory(&snapshot)
            .unwrap_or_else(|| self.settings.tool_dir.clone());
        let settings = self.settings_for_workspace(&workspace).await?;
        let mut config = settings.run_config();
        config.thinking_selection = ThinkingSelection::Unspecified;
        let (config, model_substitution) =
            vanora_core::runtime::restore_session_run_config_with_resolution(&config, &snapshot)
                .await?;

        tokio::task::spawn_blocking(move || {
            let (provider, api, model) =
                (config.provider.clone(), config.api, config.model.clone());
            let (transcript, anchor_at) =
                transcript_from_entries(snapshot.active_branch()?, anchor);
            let prompts = user_prompts_from_snapshot(&snapshot)?;
            let mut session = if new_branch {
                AgentSession::start_branch(config, settings.store.clone(), snapshot)?
            } else {
                AgentSession::resume_with_tool_dir(config, settings.store.clone(), snapshot.id)?
            };
            session.set_settings(Arc::clone(&settings.settings));
            session.set_plugins(Arc::clone(&settings.plugins));
            session.set_prompt_templates(Arc::clone(&settings.prompt_templates));
            session.set_skill_catalog(Arc::clone(&settings.skills));
            Ok(LoadedLocalSession {
                session,
                settings,
                provider,
                api,
                model,
                transcript,
                anchor_at,
                prompts,
                model_substitution,
            })
        })
        .await?
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum SessionResumeTarget {
    Id(SessionId),
    Prefix(String),
}

pub(crate) fn resolve_session_prefix(
    prefix: &str,
    ids: impl IntoIterator<Item = SessionId>,
) -> Result<SessionId> {
    let normalized = prefix.to_ascii_lowercase();
    let mut matches = ids
        .into_iter()
        .filter(|id| id.to_string().starts_with(&normalized));
    let Some(id) = matches.next() else {
        bail!("no session matches {prefix:?}");
    };
    if matches.next().is_some() {
        bail!("session ID prefix {prefix:?} is ambiguous. Enter more characters");
    }
    Ok(id)
}

impl SessionMode {
    pub(crate) fn closing_local_sessions(&self) -> Option<&ClosingLocalSessions> {
        match self {
            Self::Local(local) => Some(&local.closing_sessions),
            Self::Remote(_) => None,
        }
    }

    pub(crate) async fn create_tab(
        &self,
        id: usize,
        local_workspace: Option<&Path>,
        event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
    ) -> Result<Tab> {
        match self {
            Self::Local(local) => {
                let workspace = local_workspace.unwrap_or(&local.settings.tool_dir);
                let settings = local.settings_for_workspace(workspace).await?;
                let mut config = settings.run_config();
                if !local.signed_out
                    && !local.explicit_model
                    && let Some((provider, model)) = settings
                        .settings
                        .default_model
                        .as_deref()
                        .and_then(default_model_identity)
                {
                    let provider = provider
                        .or(settings.settings.default_provider.as_deref())
                        .unwrap_or(local.provider.id());
                    if !local.explicit_provider || provider == local.provider.id() {
                        config = config.with_preferred_model(provider, model).await?;
                    }
                }
                // A saved selection that the catalog no longer offers would be
                // resolved again on every start. Rewrite it here, where both the
                // available models and the resolved selection are known.
                let available: Vec<(&str, &str)> = local
                    .model_autocomplete_items
                    .iter()
                    .filter_map(|item| default_model_identity(&item.value))
                    .map(|(provider, model)| (provider.unwrap_or_default(), model))
                    .collect();
                let repaired = vanora_core::runtime::repair_saved_model_references_at(
                    &crate::theme::settings_path(),
                    &available,
                    (config.provider.id(), &config.model),
                )
                .unwrap_or_default();
                let changed =
                    config.provider.id() != local.provider.id() || config.model != local.model;
                let mut params = NewTabParams {
                    id,
                    provider: config.provider.clone(),
                    api: if changed { config.api } else { local.api },
                    model: config.model.clone(),
                    session: settings.create_session(config)?,
                    settings,
                    model_autocomplete_items: local.model_autocomplete_items.clone(),
                    thinking_autocomplete_items: local.thinking_autocomplete_items.clone(),
                    scoped_model_options: local.scoped_model_options.clone(),
                    keymap: local.keymap.clone(),
                    event_tx,
                };
                if !local.signed_out {
                    let info = changed.then(|| params.session.model_info()).transpose()?;
                    let mut tab = Tab::new(params);
                    if let Some(info) = info {
                        tab.app.update_model_info(&info);
                    }
                    for (saved, resolved) in repaired {
                        tab.app.append_transcript_notice(
                            "warning",
                            format!("Saved model {saved} is no longer available; using {resolved}"),
                        );
                    }
                    return Ok(tab);
                }

                // A login in another tab or process may have updated the credential store.
                let (model_config, mut warnings) = ModelConfig::load_default_lenient();
                let providers = vanora_core::runtime::configured_chat_models_with_diagnostics(
                    None,
                    None,
                    None,
                    None,
                    Some(&model_config),
                    |warning| warnings.push(warning),
                )
                .await?;
                let selected = vanora_core::runtime::select_host_chat_model(
                    &providers,
                    &params.settings.settings,
                )
                .map(|(provider, model)| format!("{}/{}", provider.provider.id(), model.id));
                for record in providers.into_iter().flat_map(|provider| provider.models) {
                    params
                        .model_autocomplete_items
                        .push(PromptAutocompleteItem::from(&record));
                    params
                        .scoped_model_options
                        .push(ScopedModelOption::from(&record));
                }
                let mut tab = Tab::new(params);
                tab.app.enter_signed_out(selected);
                for warning in warnings {
                    tab.app.append_transcript_notice("warning", warning);
                }
                Ok(tab)
            }
            Self::Remote(remote) => {
                let session_id = remote.new_session_id(None).await?;
                remote.open_tab(id, &session_id, event_tx).await
            }
        }
    }

    /// Read the branch snapshot off the input loop and restore its provider and project settings.
    /// `anchor` names the entry the tab should land on, for [`LoadedLocalSession::anchor_at`].
    #[cfg(test)]
    pub(crate) async fn load_resumed_session(
        &self,
        target: SessionResumeTarget,
        anchor: Option<EntryId>,
    ) -> Result<LoadedLocalSession> {
        self.load_resumed_session_with_prompt(target, anchor, None)
            .await
    }

    async fn load_resumed_session_with_prompt(
        &self,
        target: SessionResumeTarget,
        anchor: Option<EntryId>,
        requester: Option<(usize, &mpsc::UnboundedSender<(usize, UiEvent)>)>,
    ) -> Result<LoadedLocalSession> {
        let Self::Local(local) = self else {
            bail!("resume is not available for remote tabs");
        };
        let store = local.settings.store.clone();
        let closing_sessions = Arc::clone(&local.closing_sessions);
        let snapshot = tokio::task::spawn_blocking(move || {
            let session_id = match target {
                SessionResumeTarget::Id(id) => id,
                SessionResumeTarget::Prefix(prefix) => {
                    resolve_session_prefix(&prefix, store.list_session_ids()?)?
                }
            };
            closing_sessions.check(session_id)?;
            store.load(session_id).map_err(anyhow::Error::from)
        })
        .await??;
        if let Some((tab, events)) = requester {
            let workspace = vanora_core::runtime::session_working_directory(&snapshot)
                .unwrap_or_else(|| local.settings.tool_dir.clone());
            let config_dir = local
                .settings
                .agent_user_dir
                .parent()
                .context("missing Vanora user configuration directory")?;
            let store = vanora_core::runtime::workspace_trust::WorkspaceTrustStore::new(config_dir);
            let status = store.status(&workspace)?;
            if status.trusted.is_none() {
                let (answer, response) = tokio::sync::oneshot::channel();
                events
                    .send((
                        tab,
                        UiEvent::LocalWorkspaceTrustRequired {
                            workspace: status.workspace.clone(),
                            answer,
                        },
                    ))
                    .map_err(|_| {
                        anyhow::anyhow!("the terminal closed before reviewing workspace trust")
                    })?;
                let trusted = response.await.context("workspace review cancelled")?;
                store.set(&status.workspace, trusted)?;
            }
        }
        local.resume_snapshot(snapshot, false, anchor).await
    }

    /// Loads a selected history or resolves an ID prefix off the input loop.
    pub(crate) fn request_resume(
        &self,
        tabs: &mut [Tab],
        active_tab: &mut usize,
        target: SessionResumeTarget,
        next_tab_id: &mut usize,
        event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    ) {
        self.request_resume_at(tabs, active_tab, target, None, next_tab_id, event_tx);
    }

    /// [`SessionMode::request_resume`] that lands the new tab on entry `anchor`: its transcript
    /// says where the entry starts, for the conversation search to move to.
    pub(crate) fn request_resume_at(
        &self,
        tabs: &mut [Tab],
        active_tab: &mut usize,
        target: SessionResumeTarget,
        anchor: Option<EntryId>,
        next_tab_id: &mut usize,
        event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    ) {
        if matches!(self, Self::Local(_))
            && let SessionResumeTarget::Id(id) = target
            && let Some(position) = existing_local_tab(tabs, Some(id))
        {
            select_tab(tabs, active_tab, position, None);
            return;
        }
        let requester = &mut tabs[*active_tab];
        requester.app.status = RESUME_LOADING_STATUS.to_owned();
        match self {
            Self::Local(local) => {
                let requester = requester.id;
                let mode = self.clone();
                let event_tx = event_tx.clone();
                let target = match target {
                    SessionResumeTarget::Prefix(prefix) => {
                        SessionResumeTarget::Prefix(prefix.to_ascii_lowercase())
                    }
                    target => target,
                };
                let reservation = local.pending_sessions.reserve(target);
                tokio::spawn(async move {
                    let result = mode
                        .load_resumed_session_with_prompt(
                            reservation.as_ref().clone(),
                            anchor,
                            Some((requester, &event_tx)),
                        )
                        .await
                        .map_err(|error| format!("{error:#}"));
                    let _ = event_tx.send((
                        requester,
                        UiEvent::TabResumed {
                            result: Box::new(result),
                            _reservation: reservation,
                        },
                    ));
                });
            }
            Self::Remote(remote) => remote.request_tab(
                RemoteTabTarget::Resume { target, anchor },
                requester,
                next_tab_id,
                event_tx,
            ),
        }
    }

    /// Builds the tab around a session that was already loaded off the event loop.
    pub(crate) fn create_tab_from_resumed(
        &self,
        id: usize,
        loaded: LoadedLocalSession,
        event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
    ) -> Result<Tab> {
        match self {
            Self::Local(local) => {
                let model_substitution = loaded.model_substitution.clone();
                let mut tab = Tab::new(NewTabParams {
                    id,
                    session: loaded.session,
                    settings: loaded.settings,
                    provider: loaded.provider,
                    api: loaded.api,
                    model: loaded.model,
                    model_autocomplete_items: local.model_autocomplete_items.clone(),
                    thinking_autocomplete_items: local.thinking_autocomplete_items.clone(),
                    scoped_model_options: local.scoped_model_options.clone(),
                    keymap: local.keymap.clone(),
                    event_tx,
                });
                // The entry the resume was asked to land on keeps its place through the merge,
                // so the conversation search can move to it once the tab is laid out.
                tab.app.pending_search_anchor = tab
                    .app
                    .transcript
                    .merge_history_after_header_at(loaded.transcript, loaded.anchor_at);
                for prompt in loaded.prompts {
                    tab.app.add_prompt_history(&prompt);
                }
                if let Some((requested, resolved)) = model_substitution {
                    tab.app.append_transcript_notice(
                        "warning",
                        format!(
                            "Model {requested} is no longer available; continuing with {resolved}"
                        ),
                    );
                }
                Ok(tab)
            }
            Self::Remote(_) => bail!("resume is not available for remote tabs"),
        }
    }

    pub(crate) fn request_branch(
        &self,
        tab: &mut Tab,
        source_id: SessionId,
        point: BranchPoint,
        next_tab_id: &mut usize,
        event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    ) {
        let local = match self {
            Self::Local(local) => local,
            Self::Remote(remote) => {
                if remote.access.session_id().is_some() {
                    tab.app.status = "Branching requires access to the Core host".to_owned();
                } else {
                    remote.request_tab(
                        RemoteTabTarget::Branch(source_id, point),
                        tab,
                        next_tab_id,
                        event_tx,
                    );
                }
                return;
            }
        };
        let branch_id = SessionId::new();
        let reservations = [
            local
                .pending_sessions
                .reserve(SessionResumeTarget::Id(source_id)),
            local
                .pending_sessions
                .reserve(SessionResumeTarget::Id(branch_id)),
        ];
        tab.app.status = "Opening branch…".to_owned();
        let requester = tab.id;
        let mode = self.clone();
        let event_tx = event_tx.clone();
        tokio::spawn(async move {
            let result = mode
                .create_branched_session(source_id, point, branch_id)
                .await
                .map_err(|error| format!("{error:#}"));
            let _ = event_tx.send((
                requester,
                UiEvent::BranchedTabReady {
                    result: Box::new(result),
                    _reservations: reservations,
                },
            ));
        });
    }

    /// The store parses and copies the session file, so the branch is created off the event loop.
    async fn create_branched_session(
        &self,
        source_id: SessionId,
        point: BranchPoint,
        branch_id: SessionId,
    ) -> Result<(LoadedLocalSession, BranchPrefill)> {
        let Self::Local(local) = self else {
            bail!("branch selection is not available for remote tabs");
        };
        let store = local.settings.store.clone();
        let (branch, prefill) = tokio::task::spawn_blocking(move || {
            use vanora_core::runtime::{SessionForkPosition, select_session_fork_target};
            let (entry, position) = match point {
                BranchPoint::Current => (None, SessionForkPosition::At),
                BranchPoint::Before(entry) => (Some(entry), SessionForkPosition::Before),
            };
            let snapshot = store.load_shared(source_id)?;
            let target = select_session_fork_target(&snapshot, entry, position)?;
            let prefill = BranchPrefill::new(target.selected_text, target.selected_images)?;
            let branch = store.prepare_branch(source_id, target.entry, branch_id, None)?;
            Ok::<_, anyhow::Error>((branch, prefill))
        })
        .await??;
        Ok((local.resume_snapshot(branch, true, None).await?, prefill))
    }
}

/// Run the interactive terminal frontend with the process arguments.
pub(crate) fn split_model_patterns(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|pattern| !pattern.is_empty())
        .map(str::to_owned)
        .collect()
}

/// What startup does about project plugin trust before any tab loads plugins.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ProjectTrustDecision {
    Prompt,
    Trust,
    Skip,
}

/// Decide the startup trust action. The CLI flags and a non-interactive
/// terminal take precedence over `defaultProjectTrust`.
pub(crate) fn project_trust_decision(
    mode: preferences::ProjectTrustMode,
    interactive: bool,
    trust_project: bool,
    no_plugins: bool,
) -> ProjectTrustDecision {
    if no_plugins {
        return ProjectTrustDecision::Skip;
    }
    if trust_project {
        return ProjectTrustDecision::Trust;
    }
    if !interactive {
        return ProjectTrustDecision::Skip;
    }
    match mode {
        preferences::ProjectTrustMode::Ask => ProjectTrustDecision::Prompt,
        preferences::ProjectTrustMode::Always => ProjectTrustDecision::Trust,
        preferences::ProjectTrustMode::Never => ProjectTrustDecision::Skip,
    }
}

pub(crate) fn user_config_dir() -> Result<PathBuf> {
    vanora_core::runtime::resolve_agent_dir()
        .context("cannot locate the home directory for Vanora configuration")
}

pub(crate) fn user_agent_dir() -> Result<PathBuf> {
    user_config_dir().map(|directory| directory.join("agents"))
}

pub(crate) struct RemoteSessionWorkerParams {
    pub(crate) tab_id: usize,
    pub(crate) session_id: String,
    pub(crate) history_anchor: Option<EntryId>,
    pub(crate) peer: RemotePeer,
    pub(crate) writer: RemoteSessionWriter,
    pub(crate) reader: RemoteSessionReader,
    pub(crate) prompt_rx: mpsc::UnboundedReceiver<TuiPrompt>,
    pub(crate) queue_rx: mpsc::UnboundedReceiver<QueuedInputRequest>,
    pub(crate) dequeue_rx: mpsc::UnboundedReceiver<()>,
    pub(crate) setting_rx: mpsc::UnboundedReceiver<SessionSettingRequest>,
    pub(crate) interaction_rx: mpsc::UnboundedReceiver<RemoteInteractionReply>,
    pub(crate) cancel_rx: tokio::sync::watch::Receiver<CancelCommand>,
    pub(crate) event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
}

pub(crate) struct RemoteConnectionParams<'a> {
    pub(crate) tab_id: usize,
    pub(crate) session_id: &'a str,
    pub(crate) peer: &'a RemotePeer,
    pub(crate) writer: RemoteSessionWriter,
    pub(crate) reader: RemoteSessionReader,
    pub(crate) prompt_rx: &'a mut mpsc::UnboundedReceiver<TuiPrompt>,
    pub(crate) setting_rx: &'a mut mpsc::UnboundedReceiver<SessionSettingRequest>,
    pub(crate) interaction_rx: &'a mut mpsc::UnboundedReceiver<RemoteInteractionReply>,
    pub(crate) cancel_rx: &'a mut tokio::sync::watch::Receiver<CancelCommand>,
    pub(crate) event_tx: &'a mpsc::UnboundedSender<(usize, UiEvent)>,
    pub(crate) active_prompt: &'a mut ActiveRemotePrompt,
    pub(crate) next_command_id: &'a mut u64,
    pub(crate) interactions_open: &'a mut bool,
    pub(crate) history_loaded_once: &'a mut bool,
    pub(crate) history_anchor: Option<EntryId>,
    pub(crate) abort_pending: &'a mut bool,
    pub(crate) pending_abort_id: &'a mut Option<String>,
    pub(crate) clear_queue_pending: &'a mut bool,
    pub(crate) pending_queue_clear_id: &'a mut Option<String>,
    pub(crate) queue_clear_reason: &'a mut QueueRestoreReason,
    pub(crate) queue_clear_uncertain: &'a mut bool,
    pub(crate) cancel_event_reported: &'a mut bool,
    pub(crate) ignored_prompt_settlements: &'a mut HashSet<String>,
    pub(crate) pending_settlements: &'a mut HashMap<String, PendingRemoteSettlement>,
    pub(crate) event_decoder: &'a mut crate::remote_events::RemoteEventDecoder,
    pub(crate) event_cursors: &'a mut HashMap<String, u64>,
    pub(crate) pending_settings: &'a mut HashMap<String, SessionSettingRequest>,
    pub(crate) tracked_queue_inputs: &'a mut Vec<QueuedInputRequest>,
    pub(crate) pending_agent_settings_refreshes: &'a mut HashSet<u64>,
    pub(crate) queue_rx: &'a mut mpsc::UnboundedReceiver<QueuedInputRequest>,
    pub(crate) dequeue_rx: &'a mut mpsc::UnboundedReceiver<()>,
    pub(crate) queue_channel_open: &'a mut bool,
    pub(crate) dequeue_channel_open: &'a mut bool,
    pub(crate) setting_channel_open: &'a mut bool,
    pub(crate) prompt_id_namespace: &'a str,
}

pub(crate) struct SessionWorkerParams {
    pub(crate) tab_id: usize,
    pub(crate) session: AgentSession,
    pub(crate) queue_rx: mpsc::UnboundedReceiver<QueuedInputRequest>,
    pub(crate) dequeue_rx: mpsc::UnboundedReceiver<()>,
    pub(crate) setting_rx: mpsc::UnboundedReceiver<SessionSettingRequest>,
    pub(crate) cancel_rx: tokio::sync::watch::Receiver<CancelCommand>,
    pub(crate) event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
}

/// Split a `defaultModel` setting into an optional provider filter and a model ID.
///
/// The setting accepts Pi's `provider/model` form (split at the first slash so model IDs may
/// contain slashes) or a bare model ID, which keeps Pi's initial-provider choice.
pub(crate) fn default_model_identity(value: &str) -> Option<(Option<&str>, &str)> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    match value.split_once('/') {
        Some((provider, model)) if !provider.is_empty() && !model.is_empty() => {
            Some((Some(provider), model))
        }
        Some(_) => None,
        None => Some((None, value)),
    }
}

/// The footer's model label while no provider is signed in, as Pi shows it.
pub(crate) const SIGNED_OUT_MODEL_LABEL: &str = vanora_core::runtime::SIGNED_OUT_MODEL_ID;

/// What a signed-out tab says when it opens and when it holds a prompt back.
pub(crate) const SIGNED_OUT_STATUS: &str =
    "Not signed in · run /login to sign in to a provider, or set a provider API key and restart";

pub(crate) fn restore_session_model_selection(
    args: &mut Args,
    snapshot: &vanora_core::runtime::SessionSnapshot,
) -> Result<()> {
    if args.provider.is_some()
        || args.model.is_some()
        || args.api.is_some()
        || env::var_os("VANORA_PROVIDER").is_some()
    {
        return Ok(());
    }

    let Some(selection) = vanora_core::runtime::persisted_model_selection(snapshot)? else {
        return Ok(());
    };
    args.provider = Some(selection.provider);
    args.model = Some(selection.model_id);
    args.api = selection
        .api
        .as_deref()
        .map(|api| api.parse::<ProviderApi>())
        .transpose()?;
    Ok(())
}

pub(crate) fn validate_provider_api(
    provider: &ProviderKind,
    api: Option<ProviderApi>,
) -> Result<()> {
    let apis = provider.chat_apis();
    if apis.is_empty() {
        bail!("provider {} does not expose a chat API", provider.id());
    }
    if let Some(api) = api
        && !apis.contains(&api)
    {
        bail!(
            "provider {} does not use {api}; choose from {}",
            provider.id(),
            apis.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(())
}
