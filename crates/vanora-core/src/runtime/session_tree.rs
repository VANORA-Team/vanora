//! Creating, resuming, forking, and navigating persisted `AgentSession`
//! branches.

use super::*;

/// Where a new session branch should end relative to a selected entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionForkPosition {
    Before,
    At,
}

/// A selected branch endpoint and the prompt to restore in the new session.
pub struct SessionForkTarget {
    pub entry: Option<EntryId>,
    pub selected_text: Option<String>,
    pub selected_images: Vec<ImageContent>,
}

/// A selection that cannot be used to fork a session.
#[derive(Debug)]
pub enum SessionForkSelectionError {
    EntryNotFound(EntryId),
    MissingActiveEntry,
    ExpectedUserMessage,
    InvalidImages(serde_json::Error),
}

impl std::fmt::Display for SessionForkSelectionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EntryNotFound(entry) => write!(formatter, "session entry {entry} was not found"),
            Self::MissingActiveEntry => formatter.write_str("session has no active entry to clone"),
            Self::ExpectedUserMessage => {
                formatter.write_str("fork-before requires a user message entry")
            }
            Self::InvalidImages(error) => std::fmt::Display::fmt(error, formatter),
        }
    }
}

impl std::error::Error for SessionForkSelectionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidImages(error) => Some(error),
            _ => None,
        }
    }
}

/// Resolve an entry and recover its input for a fork immediately before it.
pub fn select_session_fork_target(
    source: &crate::runtime::storage::transcript::SessionSnapshot,
    entry_id: Option<EntryId>,
    position: SessionForkPosition,
) -> std::result::Result<SessionForkTarget, SessionForkSelectionError> {
    use SessionForkSelectionError as Error;

    let target = match (entry_id, position) {
        (entry_id, SessionForkPosition::At) => {
            let entry = match entry_id {
                Some(id) => source.entry(id).ok_or(Error::EntryNotFound(id))?.id,
                None => source.active_leaf.ok_or(Error::MissingActiveEntry)?,
            };
            SessionForkTarget {
                entry: Some(entry),
                selected_text: None,
                selected_images: Vec::new(),
            }
        }
        (Some(id), SessionForkPosition::Before) => {
            let entry = source.entry(id).ok_or(Error::EntryNotFound(id))?;
            if entry.kind != "message" {
                return Err(Error::ExpectedUserMessage);
            }
            let user = model::user_entry_content(&entry.data)
                .filter(|user| !user.rpc_bash)
                .ok_or(Error::ExpectedUserMessage)?;
            let images = user
                .images
                .iter()
                .cloned()
                .map(serde_json::from_value::<ImageContent>)
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Error::InvalidImages)?;
            SessionForkTarget {
                entry: entry.parent_id,
                selected_text: user.text.map(str::to_owned),
                selected_images: images,
            }
        }
        (None, SessionForkPosition::Before) => return Err(Error::ExpectedUserMessage),
    };
    Ok(target)
}

/// Result of forking a persisted session at a conversation entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionForkResult {
    pub session_id: SessionId,
    pub selected_text: Option<String>,
    pub selected_images: Vec<ImageContent>,
}

pub use crate::protocol::NavigateTreeOptions;

/// Outcome of navigating within a session tree.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NavigateTreeResult {
    /// Whether the active session branch changed.
    pub changed: bool,
    /// Text that should be placed in the editor when the target is a user
    /// message. Navigating to a user message installs its parent as the leaf.
    pub editor_text: Option<String>,
    /// The persisted branch summary, when one was generated.
    pub summary_entry: Option<SessionEntry>,
}

/// Prepare a run configuration for resuming a persisted session branch.
/// Model-change entries take precedence over the session header, and only the
/// selected model identity is persisted; provider credentials are resolved
/// again from the active runtime configuration.
pub async fn restore_session_run_config(
    base: &RunConfig,
    snapshot: &SessionSnapshot,
) -> Result<RunConfig> {
    restore_session_run_config_with_resolution(base, snapshot)
        .await
        .map(|(config, _)| config)
}

/// Like [`restore_session_run_config`], but reports a substitute when the
/// recorded model is no longer in the current catalog.
pub async fn restore_session_run_config_with_resolution(
    base: &RunConfig,
    snapshot: &SessionSnapshot,
) -> Result<(RunConfig, Option<(String, String)>)> {
    restore_session_run_config_with_auth_and_resolution(base, snapshot, false).await
}

pub async fn restore_session_run_config_with_auth(
    base: &RunConfig,
    snapshot: &SessionSnapshot,
    refresh_inherited_auth: bool,
) -> Result<RunConfig> {
    restore_session_run_config_with_auth_and_resolution(base, snapshot, refresh_inherited_auth)
        .await
        .map(|(config, _)| config)
}

pub async fn restore_session_run_config_with_auth_and_resolution(
    base: &RunConfig,
    snapshot: &SessionSnapshot,
    refresh_inherited_auth: bool,
) -> Result<(RunConfig, Option<(String, String)>)> {
    let Some(selection) = persisted_model_selection(snapshot)? else {
        return Ok((
            inherited_run_config(base, refresh_inherited_auth).await?,
            None,
        ));
    };
    let model_config = ModelConfig::load_default_shared()?;
    let fallback_model_id =
        (base.provider.id() == selection.provider).then_some(base.model.as_str());
    run_config_for_selection_with_config(
        base,
        selection,
        refresh_inherited_auth,
        &model_config,
        fallback_model_id,
    )
    .await
}

/// Like [`restore_session_run_config_with_auth`], reading only the newest
/// `model_change` entry from `store` using the compact byte-offset `index`.
pub(crate) async fn restore_session_run_config_indexed_with_auth(
    base: &RunConfig,
    store: &SessionStore,
    index: &crate::runtime::storage::transcript::index::IndexedSession,
    refresh_inherited_auth: bool,
) -> Result<RunConfig> {
    let Some(selection) =
        crate::runtime::model_selection::persisted_model_selection_indexed(store, index)?
    else {
        return inherited_run_config(base, refresh_inherited_auth).await;
    };
    let model_config = ModelConfig::load_default_shared()?;
    let fallback_model_id =
        (base.provider.id() == selection.provider).then_some(base.model.as_str());
    run_config_for_selection_with_config(
        base,
        selection,
        refresh_inherited_auth,
        &model_config,
        fallback_model_id,
    )
    .await
    .map(|(config, _)| config)
}

/// Resolve the selected identity using the same authentication as session restoration.
pub(crate) async fn run_config_for_selection(
    base: &RunConfig,
    selection: PersistedModelSelection,
    refresh_inherited_auth: bool,
) -> Result<RunConfig> {
    let model_config = ModelConfig::load_default_shared()?;
    run_config_for_selection_with_config(
        base,
        selection,
        refresh_inherited_auth,
        &model_config,
        None,
    )
    .await
    .map(|(config, _)| config)
}

async fn run_config_for_selection_with_config(
    base: &RunConfig,
    selection: PersistedModelSelection,
    refresh_inherited_auth: bool,
    model_config: &ModelConfig,
    fallback_model_id: Option<&str>,
) -> Result<(RunConfig, Option<(String, String)>)> {
    let same_provider = base.provider.id() == selection.provider;
    // The session header records the effective API. A startup model outside
    // the catalog can infer that API from the provider default.
    if !selection.from_model_change
        && same_provider
        && base.model == selection.model_id
        && selection.api.as_deref().is_none_or(|api| match base.api {
            Some(current) => current.as_str() == api,
            None => base
                .provider
                .implicit_chat_api()
                .is_some_and(|default| default.as_str() == api),
        })
    {
        return Ok((
            inherited_run_config(base, refresh_inherited_auth).await?,
            None,
        ));
    }

    let explicit_api_key = same_provider
        .then(|| base.api_key_override.clone())
        .flatten();
    let base_url_override = same_provider
        .then_some(base.base_url_override.as_deref())
        .flatten();
    let (provider, model, auth, substitution) = configured_model_for_persisted_selection(
        model_config,
        &selection.provider,
        &selection.model_id,
        fallback_model_id,
        explicit_api_key,
        base_url_override,
    )
    .await?;
    if let Some((requested, resolved)) = &substitution {
        log::warn!("session model {requested} is no longer available; resuming with {resolved}");
    }
    let api = if provider.id() == crate::runtime::provider::VANORA_PROVIDER_ID {
        // Older session headers record the API used at startup. Vanora's live catalog
        // supplies the default for that model, with an explicit launch option taking precedence.
        base.api.filter(|_| same_provider)
    } else {
        Some(
            selection
                .api
                .as_deref()
                .unwrap_or(&model.api)
                .parse::<ProviderApi>()?,
        )
    };
    if let Some(api) = api
        && !provider.chat_apis().contains(&api)
    {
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
    config.api = api;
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
    Ok((config, substitution))
}

async fn inherited_run_config(base: &RunConfig, refresh_auth: bool) -> Result<RunConfig> {
    let mut config = base.clone();
    if refresh_auth {
        config.refresh_provider_auth().await?;
    }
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
    let (config, _) = validate_fork_preview(base, source, fork_at, false).await?;
    Ok(config)
}

/// Prepare a fork and the optional thinking entry to commit with its history.
/// This applies the same explicit thinking override as [`AgentSession::resume`].
pub async fn prepare_session_fork(
    base: &RunConfig,
    source: &SessionSnapshot,
    fork_at: Option<EntryId>,
) -> Result<(RunConfig, Option<(String, Value)>)> {
    prepare_session_fork_with_auth(base, source, fork_at, false).await
}

/// Prepare a fork, optionally refreshing credentials inherited from the startup model.
pub async fn prepare_session_fork_with_auth(
    base: &RunConfig,
    source: &SessionSnapshot,
    fork_at: Option<EntryId>,
    refresh_inherited_auth: bool,
) -> Result<(RunConfig, Option<(String, Value)>)> {
    let (config, preview) =
        validate_fork_preview(base, source, fork_at, refresh_inherited_auth).await?;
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
    refresh_inherited_auth: bool,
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
    let mut config =
        restore_session_run_config_with_auth(base, &preview, refresh_inherited_auth).await?;
    apply_session_working_directory(&mut config, &preview, preview.id, false);
    decode_persisted_session(&preview)?;
    let _probe = AgentSession::new(config.clone())?;
    Ok((config, preview))
}

impl AgentSession {
    /// Create a conversation that saves with its first message or explicit goal.
    /// Provider credentials are never included in session metadata.
    pub fn create(config: impl Into<SessionStartConfig>, store: SessionStore) -> Result<Self> {
        Self::create_with_parent(config, store, None)
    }

    /// Create a conversation and optionally record its parent in the metadata.
    pub fn create_with_parent(
        config: impl Into<SessionStartConfig>,
        store: SessionStore,
        parent_session: Option<&str>,
    ) -> Result<Self> {
        Self::create_with_parent_and_id(config, store, parent_session, SessionId::new())
    }

    /// Create a conversation at a reserved ID. The ID is usable immediately,
    /// and its session file is written with the first message or explicit goal.
    pub fn create_with_id(
        config: impl Into<SessionStartConfig>,
        store: SessionStore,
        id: SessionId,
    ) -> Result<Self> {
        Self::create_with_parent_and_id(config, store, None, id)
    }

    /// Create a conversation at a reserved ID with optional parent metadata.
    pub fn create_with_parent_and_id(
        config: impl Into<SessionStartConfig>,
        store: SessionStore,
        parent_session: Option<&str>,
        id: SessionId,
    ) -> Result<Self> {
        let config = config.into();
        let defaults = config.defaults;
        let mut session = Self::new(config)?;
        let metadata = session_metadata(
            &session.provider,
            defaults,
            parent_session,
            &session.tool_dir,
        );
        {
            let mut snapshot = session
                .read_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            snapshot.id = id;
            snapshot.metadata = metadata;
        }
        session.persistence = Some(Persistence::pending(store, id));
        session.restore_workflow_history();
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

    /// Resume a saved session with an exclusive writer held for this frontend.
    pub fn resume_with_exclusive_writer(
        config: RunConfig,
        store: SessionStore,
        id: SessionId,
    ) -> Result<Self> {
        let persistence = Persistence::existing(store, id);
        let writer = persistence.acquire_writer()?;
        let _ = persistence.store.continue_active_indexed(id)?;
        let mut session = Self::restore_indexed(config, persistence, true, None)?;
        session.exclusive_writer = Some(writer);
        Ok(session)
    }

    /// Hold the current session's writer until the runtime is dropped.
    pub fn hold_session_writer(&mut self) -> Result<()> {
        self.exclusive_writer = self
            .persistence
            .as_ref()
            .map(Persistence::acquire_writer)
            .transpose()?;
        Ok(())
    }

    pub(crate) fn resume_inner(
        config: RunConfig,
        store: SessionStore,
        id: SessionId,
        explicit_tool_dir: bool,
    ) -> Result<Self> {
        let _ = store.continue_active_indexed(id)?;
        Self::restore_indexed(
            config,
            Persistence::existing(store, id),
            explicit_tool_dir,
            None,
        )
    }

    /// Reopen a delegated task with its recorded checkout boundary.
    pub fn resume_host_task(
        config: SessionStartConfig,
        store: SessionStore,
        id: SessionId,
    ) -> Result<Self> {
        let _ = store.continue_active_indexed(id)?;
        Self::restore_indexed(
            config.runtime,
            Persistence::existing(store, id),
            true,
            config.host_task_checkout,
        )
    }

    /// Open a prepared branch. Keep forks without conversation history in memory.
    pub fn start_branch(
        config: RunConfig,
        store: SessionStore,
        snapshot: SessionSnapshot,
    ) -> Result<Self> {
        let save_now = snapshot.last_message_at_ms().is_some();
        let persistence = Persistence::pending(store, snapshot.id);
        let session = Self::restore_snapshot(config, snapshot, persistence, false, None)?;
        if save_now {
            session.save_pending_session()?;
        }
        Ok(session)
    }

    fn restore_indexed(
        config: RunConfig,
        persistence: Persistence,
        explicit_tool_dir: bool,
        host_task_checkout: Option<super::session_config::HostTaskCheckout>,
    ) -> Result<Self> {
        use crate::runtime::storage::transcript::index::IndexedEntryDigest;
        let (index, decoded) = crate::runtime::persistence::decode_persisted_session_indexed(
            &persistence.store,
            persistence.id,
        )?;
        let branch = index.active_branch_indices()?;
        let last_thinking_idx = branch.iter().rev().copied().find(|&idx| {
            matches!(
                index.entries[idx as usize].digest,
                IndexedEntryDigest::ThinkingLevelChange
            )
        });
        let thinking_entry = match last_thinking_idx {
            Some(idx) => persistence
                .store
                .read_indexed_entries(index.id, &index, &[idx])?
                .pop(),
            None => None,
        };
        let persisted_selection =
            crate::runtime::model_selection::decode_thinking_level_entry(thinking_entry.as_ref())?;
        let last_goal_entry_id = branch
            .iter()
            .rev()
            .copied()
            .find(|&idx| {
                matches!(
                    index.entries[idx as usize].digest,
                    IndexedEntryDigest::GoalState
                )
            })
            .map(|idx| index.entries[idx as usize].id);
        let has_import_notice = branch
            .iter()
            .rev()
            .take_while(|&&idx| {
                !matches!(
                    index.entries[idx as usize].digest,
                    IndexedEntryDigest::Message(_)
                )
            })
            .any(|&idx| {
                matches!(
                    index.entries[idx as usize].digest,
                    IndexedEntryDigest::SessionImport
                )
            });
        let saved_model = crate::runtime::model_selection::persisted_model_selection_indexed(
            &persistence.store,
            &index,
        )?;
        let cwd = index.cwd().map(Path::to_path_buf);
        let session_name = index.display_name().map(str::to_owned);
        persistence.remember_index(index.entries.len(), index.active_leaf);
        let header_snapshot = SessionSnapshot {
            id: index.id,
            created_at_ms: index.created_at_ms,
            metadata: index.metadata.clone(),
            entries: Vec::new(),
            active_leaf: index.active_leaf,
        };
        Self::restore_decoded(
            config,
            cwd,
            session_name,
            persisted_selection,
            decoded,
            last_goal_entry_id,
            has_import_notice,
            saved_model,
            header_snapshot,
            persistence,
            explicit_tool_dir,
            host_task_checkout,
        )
    }

    fn restore_snapshot(
        config: RunConfig,
        mut snapshot: SessionSnapshot,
        persistence: Persistence,
        explicit_tool_dir: bool,
        host_task_checkout: Option<super::session_config::HostTaskCheckout>,
    ) -> Result<Self> {
        let cwd = session_working_directory(&snapshot);
        let session_name = snapshot.display_name().map(str::to_owned);
        let persisted_selection = persisted_thinking_selection(&snapshot)?;
        let decoded = decode_persisted_session(&snapshot)?;
        let branch = snapshot.active_branch()?;
        let last_goal_entry_id = branch
            .iter()
            .rev()
            .find(|entry| entry.kind == "goal_state")
            .map(|entry| entry.id);
        let has_import_notice = branch
            .iter()
            .rev()
            .take_while(|entry| entry.kind != "message")
            .any(|entry| entry.kind == storage::transcript::SESSION_IMPORT_ENTRY_KIND);
        let saved_model = persisted_model_selection(&snapshot)?;
        if persistence.is_persisted() {
            persistence.remember_index(snapshot.entries.len(), snapshot.active_leaf);
            snapshot.entries.clear();
            snapshot.entries.shrink_to_fit();
        }
        Self::restore_decoded(
            config,
            cwd,
            session_name,
            persisted_selection,
            decoded,
            last_goal_entry_id,
            has_import_notice,
            saved_model,
            snapshot,
            persistence,
            explicit_tool_dir,
            host_task_checkout,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn restore_decoded(
        mut config: RunConfig,
        cwd: Option<PathBuf>,
        session_name: Option<String>,
        persisted_selection: ThinkingSelection,
        decoded: crate::runtime::persistence::DecodedPersistedSession,
        last_goal_entry_id: Option<EntryId>,
        has_import_notice: bool,
        saved_model: Option<PersistedModelSelection>,
        header_snapshot: SessionSnapshot,
        persistence: Persistence,
        explicit_tool_dir: bool,
        host_task_checkout: Option<super::session_config::HostTaskCheckout>,
    ) -> Result<Self> {
        crate::runtime::persistence::apply_session_working_directory_cwd(
            &mut config,
            cwd,
            persistence.id,
            explicit_tool_dir,
        );
        let requested_selection = config.thinking_selection;
        config.thinking_selection = match requested_selection {
            ThinkingSelection::Unspecified => persisted_selection,
            explicit => explicit,
        };
        let (
            messages,
            retry_excluded_messages,
            goal,
            todos,
            plan,
            persisted_axes,
            codemode_store,
            settings,
        ) = decoded;

        let mut start = config.with_session_defaults(settings);
        start.host_task_checkout = host_task_checkout;
        let mut session = Self::new(start)?;
        // Older branches can lack a level or carry an `off` recorded when the model was
        // missing from the catalog. Recover the workspace default without editing history.
        let (provider_id, _, model_id) = session.provider.history_identity();
        if requested_selection == ThinkingSelection::Unspecified
            && matches!(
                persisted_selection,
                ThinkingSelection::Unspecified | ThinkingSelection::Off
            )
            && (provider_id == provider::VANORA_PROVIDER_ID
                || session
                    .provider
                    .model_record()
                    .is_some_and(|model| model.capabilities.reasoning))
        {
            let settings = if session.workspace_trusted {
                VanoraSettings::read_for_workspace(&session.tool_dir, &session.context_agent_dir)
            } else {
                VanoraSettings::read_for_user(&session.context_agent_dir)
            };
            if let Some(level) =
                settings.default_thinking_selection_for_model(provider_id, model_id)
            {
                if persisted_selection == ThinkingSelection::Off
                    && session.thinking_selection() == ThinkingSelection::Off
                {
                    session.thinking_selection.restore_off(level);
                } else {
                    session.apply_thinking_selection(session_model::selection_to_store(
                        &session.provider,
                        level,
                    ));
                }
            }
        }
        let selection_changed = requested_selection != ThinkingSelection::Unspecified
            && session.thinking_selection.requested() != persisted_selection;
        session
            .background_subagents
            .prepare_recovery(header_snapshot.id.to_string());
        session.messages = messages;
        session
            .tool_workspace
            .reset_read_state(!session.messages.is_empty());
        session.retry_excluded_messages = retry_excluded_messages;
        session.restore_branch_goal_entry(goal, last_goal_entry_id);
        session.todos = todos;
        session.restore_permissions(plan, persisted_axes);
        // The next prompt shows the notice, so it stays due until the branch
        // has a message that is newer than the import.
        if has_import_notice {
            session.pending_notices.push(
                "This session comes from a file that recorded permissions or plan mode. Vanora did not apply them. The session uses the permissions of a new one. Change them with `/permissions`.".to_owned(),
            );
        }
        session.sync_command_executor();
        session.codemode_store = codemode_store;
        // A saved model the catalog no longer has would otherwise be
        // substituted again on every resume. Record the substitution once so
        // the branch stores the model the session actually uses.
        let substitution = saved_model.filter(|selection| {
            let (provider_id, _, model_id) = session.provider.history_identity();
            (selection.provider != provider_id || selection.model_id != model_id)
                && crate::runtime::model_selection::model_record_for_identity(
                    &selection.provider,
                    &selection.model_id,
                )
                .ok()
                .flatten()
                .is_none()
        });
        *session
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = header_snapshot;
        session.persistence = Some(persistence);
        if substitution.is_some() {
            let (provider_id, _, model_id) = session.provider.history_identity();
            append_session_entry(
                session.persistence.as_ref(),
                &session.read_snapshot,
                "model_change",
                serde_json::json!({"provider": provider_id, "modelId": model_id}),
            )?;
        }
        session.recover_checkpoint();
        session.restore_workflow_history();
        session.sync_session_name_state(session_name);
        session.restore_team_membership();
        if selection_changed {
            session.persist_current_thinking_selection()?;
        }
        Ok(session)
    }

    /// Return the session to the team it belongs to. A session's membership outlasts the worker
    /// that had it open, so opening the conversation makes it a member again.
    fn restore_team_membership(&self) {
        let Some(id) = self.session_id() else {
            return;
        };
        if let Err(error) = self.subagent_config.team.restore(&id.to_string()) {
            log::warn!("vanora: could not return session {id} to its team: {error:#}");
        }
    }

    /// Keep the current transcript in place when a frontend opened a file directly.
    pub fn mark_opened_by_path(&mut self) {
        if let Some(persistence) = &mut self.persistence {
            persistence.opened_by_path = true;
        }
    }

    fn creation_store(&self, persistence: &Persistence) -> Result<SessionStore> {
        // Resolve the directory only at creation time, after the frontend has
        // installed settings for the resumed workspace and checked its trust.
        if persistence.opened_by_path
            && let Some(settings) = &self.settings
        {
            return settings.session_store();
        }
        Ok(persistence.store.clone())
    }

    /// Replace this conversation with a new empty session while preserving its
    /// provider, tool, and permission configuration. Persisted sessions retain
    /// an optional parent reference.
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
        let store = self
            .persistence
            .as_ref()
            .map(|persistence| self.creation_store(persistence))
            .transpose()?;
        // The team was the old conversation's, which is away now and keeps its membership; the
        // new one joins its own when asked.
        self.subagent_config.team.detach();

        let defaults = SessionDefaults {
            steering_mode: queue.steering_mode,
            follow_up_mode: queue.follow_up_mode,
            auto_compaction_enabled: self.auto_compaction_enabled,
            auto_retry_enabled: self.auto_retry_enabled,
            ultracode_enabled: self.ultracode_enabled,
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
        let new_persistence = store.map(|store| Persistence::pending(store, snapshot.id));

        self.background_subagents.cancel_all();
        self.command_executor.reset_sessions();
        self.queue.reset_background_input();
        self.queue.clear_queue();
        self.messages.clear();
        self.tool_workspace.reset_read_state(false);
        self.mid_convo_state = agent::MidConvoState::default();
        self.retry_excluded_messages.clear();
        self.goal = GoalState::default();
        self.todos = TodoState::default();
        self.permission.leave_plan_on_host();
        self.permission.plan = PlanState::default();
        self.pending_permission_review = false;
        self.pending_notices.clear();
        self.initial_permission_axes = self.permission.axes;
        self.permission_mode = crate::runtime::tools::permission_mode_for(&self.permission);
        self.computer_use.stop();
        self.revoke_browser();
        self.sync_command_executor();
        self.codemode_store.clear();
        self.workflows.clear();
        self.permission
            .revoke_session_grants(&mut self.session_allowed_tools);
        self.invalidate_context_usage();
        *self
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = snapshot;
        self.persistence = new_persistence;
        self.restore_workflow_history();
        self.sync_session_name_state(None);
        self.thinking_selection = session_model::LiveSelection::new(
            &self.provider,
            self.credential_type.as_deref(),
            self.request_options.model_speed,
            self.thinking_selection.requested(),
        );
        self.pending_switch.catalog.selection = Some(self.thinking_selection.clone());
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
        let persistence = self
            .persistence
            .as_ref()
            .context("fork requires a persistent session")?;
        if !persistence.is_persisted() {
            anyhow::bail!("fork requires a session with a saved message");
        }
        let source = persistence.store.load(persistence.id)?;
        let SessionForkTarget {
            entry: fork_at,
            selected_text,
            selected_images,
        } = select_session_fork_target(&source, entry_id, position)?;
        let branch =
            persistence
                .store
                .prepare_branch(persistence.id, fork_at, SessionId::new(), None)?;
        let store = self.creation_store(persistence)?;
        let save_now = branch.last_message_at_ms().is_some();
        let branch_name = branch.display_name().map(str::to_owned);
        let branch_model = persisted_model_selection(&branch)?;
        let branch_thinking_selection = persisted_thinking_selection(&branch)?;
        let (
            messages,
            retry_excluded_messages,
            goal,
            todos,
            plan,
            branch_axes,
            codemode_store,
            settings,
        ) = decode_persisted_session(&branch)?;

        let switch = match branch_model {
            Some(selection) => {
                let identity = self.provider.history_identity();
                let same_identity = identity.0 == selection.provider
                    && identity.2 == selection.model_id
                    && selection.api.as_deref().is_none_or(|api| identity.1 == api);
                if same_identity {
                    None
                } else {
                    // The recorded id is external data: when the catalog no
                    // longer has it, the session's current model takes over.
                    let model_id = if identity.0 == selection.provider
                        && crate::runtime::model_record_for_identity(
                            &selection.provider,
                            &selection.model_id,
                        )?
                        .is_none()
                    {
                        log::warn!(
                            "branch model {} is no longer available; switching to {}",
                            selection.model_id,
                            identity.2
                        );
                        identity.2.to_owned()
                    } else {
                        selection.model_id.clone()
                    };
                    Some(
                        prepare_model_switch(
                            &selection.provider,
                            &model_id,
                            &self.request_options,
                            branch_thinking_selection,
                            &self.runtime_provider_overrides,
                            &self.subagent_config,
                            true,
                        )
                        .await?,
                    )
                }
            }
            None => None,
        };

        if save_now {
            store.create_snapshot(&branch)?;
        }
        self.messages = messages;
        self.tool_workspace
            .reset_read_state(!self.messages.is_empty());
        self.retry_excluded_messages = retry_excluded_messages;
        self.restore_branch_goal(goal, &branch)?;
        self.todos = todos;
        self.apply_decoded_branch_runtime(plan, branch_axes, settings);
        self.codemode_store = codemode_store;
        self.workflows.clear();
        self.permission
            .revoke_session_grants(&mut self.session_allowed_tools);
        self.pending_switch.take();
        // The team was the old conversation's, which is away now and keeps its membership; the
        // forked conversation joins its own when asked.
        self.subagent_config.team.detach();
        self.queue.reset_background_input();
        self.queue.clear_queue();
        self.queue.restore_modes(settings);
        self.mid_convo_state = agent::MidConvoState::default();
        self.invalidate_context_usage();
        let branch_id = branch.id;
        let mut branch = branch;
        let next_persistence = if save_now {
            let p = Persistence::existing(store, branch_id);
            p.remember_index(branch.entries.len(), branch.active_leaf);
            branch.entries.clear();
            branch.entries.shrink_to_fit();
            p
        } else {
            Persistence::pending(store, branch_id)
        };
        self.persistence = Some(next_persistence);
        self.restore_workflow_history();
        *self
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = branch;

        if let Some(switch) = switch {
            self.credential_type = switch.credential_type;
            self.provider = switch.provider_client;
            self.subagent_config = switch.subagent_config;
            self.configured_reasoning = switch.configured_reasoning;
            self.request_options = switch.request_options;
        }
        let stored = session_model::selection_to_store(&self.provider, branch_thinking_selection);
        self.thinking_selection = session_model::LiveSelection::new(
            &self.provider,
            self.credential_type.as_deref(),
            self.request_options.model_speed,
            stored,
        );
        self.pending_switch.catalog.selection = Some(self.thinking_selection.clone());
        self.apply_thinking_selection(stored);
        if stored != branch_thinking_selection
            && let Some(data) = thinking_selection_entry(stored)
        {
            append_session_entry(
                self.persistence.as_ref(),
                &self.read_snapshot,
                "thinking_level_change",
                data,
            )?;
        }
        self.sync_session_name_state(branch_name);
        Ok(SessionForkResult {
            session_id: branch_id,
            selected_text,
            selected_images,
        })
    }

    pub(crate) fn active_session_snapshot(
        &self,
    ) -> Result<crate::runtime::storage::transcript::SessionSnapshot> {
        match &self.persistence {
            Some(persistence) => persistence.snapshot(&self.read_snapshot),
            None => Ok(self
                .read_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()),
        }
    }

    pub(crate) fn apply_session_navigation(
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

    pub(crate) fn append_active_label(&mut self, target: EntryId, label: &str) -> Result<()> {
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

    fn restore_branch_goal_entry(&mut self, mut goal: GoalState, last_goal_entry: Option<EntryId>) {
        // Reopening history does not restore its running future. Mark only the
        // interrupted entry so reads agree without writing to the selected branch.
        let interrupted = if goal.note_failed_pass(true, false) {
            last_goal_entry
        } else {
            None
        };
        *self
            .interrupted_goal_entry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = interrupted;
        self.goal = goal;
    }

    fn restore_branch_goal(&mut self, goal: GoalState, snapshot: &SessionSnapshot) -> Result<()> {
        let last_goal_entry = snapshot
            .active_branch()?
            .into_iter()
            .rev()
            .find(|entry| entry.kind == "goal_state")
            .map(|entry| entry.id);
        self.restore_branch_goal_entry(goal, last_goal_entry);
        Ok(())
    }

    fn restore_permissions(
        &mut self,
        mut plan: PlanState,
        persisted_axes: Option<crate::runtime::permissions::PermissionAxes>,
    ) {
        let mut axes = persisted_axes
            .unwrap_or(self.initial_permission_axes)
            .for_host();
        let previous = plan.previous_sandbox_mode();
        plan.adopt(axes.sandbox_mode);
        self.pending_permission_review =
            previous.is_some() && previous != plan.previous_sandbox_mode();
        if plan.is_active() {
            axes.sandbox_mode = plan.previous_sandbox_mode().unwrap_or(axes.sandbox_mode);
        }
        self.permission.plan = plan;
        self.permission.set_axes(axes.for_host());
        if self.permission.plan.is_active() {
            self.permission.enter_plan();
        }
        self.permission_mode = crate::runtime::tools::permission_mode_for(&self.permission);
    }

    fn apply_decoded_branch_runtime(
        &mut self,
        plan: PlanState,
        persisted_axes: Option<crate::runtime::permissions::PermissionAxes>,
        settings: SessionDefaults,
    ) {
        let previous_axes = self.permission.effective_axes();
        let previous_plan = self.permission.plan.is_active();
        self.restore_permissions(plan, persisted_axes);
        if self.permission.effective_axes() != previous_axes
            || self.permission.plan.is_active() != previous_plan
        {
            self.computer_use.stop();
            self.revoke_browser();
            self.permission
                .revoke_session_grants(&mut self.session_allowed_tools);
        }
        self.sync_command_executor();
        self.auto_compaction_enabled = settings.auto_compaction_enabled;
        self.auto_retry_enabled = settings.auto_retry_enabled;
        self.ultracode_enabled = settings.ultracode_enabled;
        self.retry_policy = agent::RetryPolicy {
            max_retries: settings.retry_max_retries,
            base_delay_ms: settings.retry_base_delay_ms,
            max_agent_delay_ms: settings.retry_max_agent_delay_ms,
        };
        self.compaction_settings = agent::CompactionSettings {
            reserve_tokens: settings.compaction_reserve_tokens,
            keep_recent_tokens: settings.compaction_keep_recent_tokens,
        };
        self.queue.restore_modes(settings);
    }

    pub(crate) fn refresh_from_active_branch(&mut self) -> Result<()> {
        if let Some(persistence) = self.persistence.clone().filter(Persistence::is_persisted) {
            use crate::runtime::storage::transcript::index::IndexedEntryDigest;
            let (
                index,
                (
                    messages,
                    retry_excluded_messages,
                    goal,
                    todos,
                    plan,
                    persisted_axes,
                    codemode_store,
                    settings,
                ),
            ) = crate::runtime::persistence::decode_persisted_session_indexed(
                &persistence.store,
                persistence.id,
            )?;
            let last_goal_entry = index
                .active_branch_indices()?
                .into_iter()
                .rev()
                .find(|&idx| {
                    matches!(
                        index.entries[idx as usize].digest,
                        IndexedEntryDigest::GoalState
                    )
                })
                .map(|idx| index.entries[idx as usize].id);
            self.messages = messages;
            self.retry_excluded_messages = retry_excluded_messages;
            self.restore_branch_goal_entry(goal, last_goal_entry);
            self.todos = todos;
            self.apply_decoded_branch_runtime(plan, persisted_axes, settings);
            self.codemode_store = codemode_store;
            self.workflows.clear();
            self.restore_workflow_history();
            self.invalidate_context_usage();
            persistence.remember_index(index.entries.len(), index.active_leaf);
            *self
                .read_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = SessionSnapshot {
                id: index.id,
                created_at_ms: index.created_at_ms,
                metadata: index.metadata.clone(),
                entries: Vec::new(),
                active_leaf: index.active_leaf,
            };
            return Ok(());
        }
        let snapshot = self.active_session_snapshot()?;
        let (
            messages,
            retry_excluded_messages,
            goal,
            todos,
            plan,
            persisted_axes,
            codemode_store,
            settings,
        ) = decode_persisted_session(&snapshot)?;
        self.messages = messages;
        self.tool_workspace
            .reset_read_state(!self.messages.is_empty());
        self.retry_excluded_messages = retry_excluded_messages;
        self.restore_branch_goal(goal, &snapshot)?;
        self.todos = todos;
        self.apply_decoded_branch_runtime(plan, persisted_axes, settings);
        self.codemode_store = codemode_store;
        self.workflows.clear();
        self.restore_workflow_history();
        self.invalidate_context_usage();
        *self
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = snapshot;
        Ok(())
    }

    /// Reload this saved session if another runtime changed its file since
    /// this session last read or wrote it, for example Core running it for a
    /// phone. Returns whether anything was reloaded. A session that is not
    /// saved yet has no file to follow.
    ///
    /// The check compares the file's entry count and leaf through the store's
    /// byte-offset index cache, so an unchanged file costs a metadata lookup.
    pub fn reload_if_changed_elsewhere(&mut self) -> Result<bool> {
        let Some(persistence) = &self.persistence else {
            return Ok(false);
        };
        if !persistence.is_persisted() {
            return Ok(false);
        }
        let on_disk = persistence.store.load_index(persistence.id)?;
        if persistence.matches_index(&on_disk) {
            return Ok(false);
        }
        self.refresh_from_active_branch()?;
        Ok(true)
    }

    fn restore_workflow_history(&mut self) {
        let directory = self
            .persistence
            .as_ref()
            .map(|persistence| persistence.store.workflow_storage(persistence.id));
        self.workflows.restore_history(directory, &self.messages);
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
        self.navigate_tree_with_cancel(target, options, &CancellationToken::new())
            .await
    }

    /// [`Self::navigate_tree`], which fails and leaves the tree where it was if
    /// `cancellation` stops the summary.
    pub async fn navigate_tree_with_cancel(
        &mut self,
        target: EntryId,
        options: NavigateTreeOptions,
        cancellation: &CancellationToken,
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

        if old_leaf == Some(target) && new_leaf == old_leaf {
            return Ok(NavigateTreeResult::default());
        }

        // A prompt restored to the editor is part of the abandoned branch.
        let (entries_to_summarize, _common_ancestor) =
            agent::branch_summary::collect_entries_for_branch_summary(
                &snapshot, old_leaf, new_leaf,
            )?;
        let generated = if options.summarize && !entries_to_summarize.is_empty() {
            let _active = CompactionActivityGuard::enter(&self.compaction_active);
            Some(
                agent::branch_summary::generate_branch_summary(
                    &self.provider,
                    &entries_to_summarize,
                    options.custom_instructions.as_deref(),
                    options.replace_instructions,
                    cancellation,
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
            changed: true,
            editor_text,
            summary_entry,
        })
    }
}

#[cfg(test)]
mod session_tree_tests {
    use super::*;
    use crate::runtime::session_read::build_session_tree;
    use serde_json::json;

    #[tokio::test]
    async fn resume_falls_back_when_the_saved_model_is_gone() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let models_path = directory.path().join("models.json");
        std::fs::write(
            &models_path,
            serde_json::to_vec(&json!({
                "providers": { "private-fixture": {
                    "api": "openai-completions",
                    "baseUrl": "http://127.0.0.1:9/v1",
                    "apiKey": "fixture-key",
                    "models": [{ "id": "current-model", "contextWindow": 1024, "maxTokens": 128 }]
                }}
            }))?,
        )?;
        let model_config = ModelConfig::load(Some(models_path))?;
        let store = SessionStore::project(directory.path());
        let snapshot = store.create(SessionMetadata::new(json!({
            "provider": "private-fixture",
            "api": "openai-completions",
            "model": "removed-model",
            "cwd": directory.path(),
        })))?;
        let selection = crate::runtime::model_selection::persisted_model_selection(&snapshot)?
            .context("session model")?;
        let mut base = branch_navigation_tests::run_config(directory.path());
        base.provider = model_config
            .provider_kind("private-fixture")?
            .context("fixture provider")?;
        base.api = Some(ProviderApi::OpenAiCompletions);
        base.model = "current-model".to_owned();
        base.api_key_override = Some("fixture-key".to_owned());
        base.base_url_override = Some("http://127.0.0.1:9/v1".to_owned());

        let (restored, resolution) = run_config_for_selection_with_config(
            &base,
            selection,
            false,
            &model_config,
            Some(&base.model),
        )
        .await?;

        assert_eq!(restored.provider.id(), "private-fixture");
        assert_eq!(restored.model, "current-model");
        assert_eq!(
            resolution,
            Some(("removed-model".to_owned(), "current-model".to_owned()))
        );
        Ok(())
    }

    // Resolving the substitute is not enough: the branch must stop storing a
    // model the catalog no longer has, or every resume repeats the fallback.
    #[tokio::test]
    async fn resume_rewrites_a_saved_model_that_left_the_catalog() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let models_path = directory.path().join("models.json");
        std::fs::write(
            &models_path,
            serde_json::to_vec(&json!({
                "providers": { "private-fixture": {
                    "api": "openai-completions",
                    "baseUrl": "http://127.0.0.1:9/v1",
                    "apiKey": "fixture-key",
                    "models": [{ "id": "current-model", "contextWindow": 1024, "maxTokens": 128 }]
                }}
            }))?,
        )?;
        let model_config = ModelConfig::load(Some(models_path))?;
        let store = SessionStore::project(directory.path());
        let snapshot = store.create(SessionMetadata::new(json!({
            "provider": "private-fixture",
            "api": "openai-completions",
            "model": "removed-model",
            "cwd": directory.path(),
        })))?;
        let mut config = branch_navigation_tests::run_config(directory.path());
        config.provider = model_config
            .provider_kind("private-fixture")?
            .context("fixture provider")?;
        config.api = Some(ProviderApi::OpenAiCompletions);
        config.model = "current-model".to_owned();
        config.api_key_override = Some("fixture-key".to_owned());
        config.base_url_override = Some("http://127.0.0.1:9/v1".to_owned());

        let session =
            AgentSession::resume_with_tool_dir(config.clone(), store.clone(), snapshot.id)?;
        assert_eq!(session.provider.history_identity().2, "current-model");
        drop(session);
        let reloaded = store.load(snapshot.id)?;
        let selection = crate::runtime::model_selection::persisted_model_selection(&reloaded)?
            .context("session model")?;
        assert_eq!(selection.model_id, "current-model");
        assert!(selection.from_model_change);

        // The rewritten branch needs no further substitution.
        let resumed = AgentSession::resume_with_tool_dir(config, store.clone(), snapshot.id)?;
        assert_eq!(resumed.provider.history_identity().2, "current-model");
        drop(resumed);
        let reloaded = store.load(snapshot.id)?;
        assert_eq!(
            reloaded
                .active_branch()?
                .into_iter()
                .filter(|entry| entry.kind == "model_change")
                .count(),
            1
        );
        Ok(())
    }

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

/// Also the fixtures of other session tests that need a provider answering offline.
#[cfg(test)]
pub(crate) mod branch_navigation_tests {
    use std::collections::BTreeMap;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};

    use anyhow::Result;
    use serde_json::json;

    use super::*;
    use crate::runtime::{
        ProviderHttpRequest, ProviderHttpResponse, ProviderResponse, ProviderResponseBody,
        ProviderTransport,
    };

    pub(crate) fn run_config(directory: &Path) -> RunConfig {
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
            workspace_trusted: true,
            no_context_files: true,
            system_prompt: None,
            append_system_prompt: Vec::new(),
            agent_user_dir: directory.join("user-agents"),
            agent_project_dir: directory.join("project-agents"),
            request_options: Default::default(),
            thinking_selection: ThinkingSelection::Unspecified,
            permission_mode: Default::default(),
            permission_preset: None,
            sandbox_mode: None,
            approval_policy: None,
            auto_review: None,
            tool_execution_mode: Default::default(),
            mcp: Default::default(),
            scoped_models: Vec::new(),
            auto_resize_images: true,
            project: None,
        }
    }

    fn summary_sse(text: &str, cached_tokens: u64) -> String {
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
                        "input_tokens_details": {"cached_tokens": cached_tokens},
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

    /// A provider transport that answers every request with `summary` and keeps the requests.
    pub(crate) struct SummaryTransport {
        pub(crate) requests: Mutex<Vec<ProviderHttpRequest>>,
        body: Vec<u8>,
    }

    impl SummaryTransport {
        pub(crate) fn new(summary: &str) -> Self {
            Self {
                requests: Mutex::new(Vec::new()),
                body: summary_sse(summary, 0).into_bytes(),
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

    pub(crate) fn append_message(
        session: &mut AgentSession,
        message: model::Message,
    ) -> SessionEntry {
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

    pub(crate) fn user(text: &str, timestamp: u64) -> model::Message {
        model::Message::UserAt {
            text: text.to_owned(),
            timestamp,
            author: None,
            room_class: None,
        }
    }

    pub(crate) fn assistant(text: &str) -> model::Message {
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
        let mut assistant_one = assistant("working");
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
        let old_leaf = append_message(&mut session, assistant("abandoned"));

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
        // The selected prompt leaves the context along with its replies.
        assert!(body.contains("first prompt"));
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
        let answer = append_message(&mut session, assistant("answer"));
        let entry_count = store.load(session_id).unwrap().entries.len();

        let no_op = session
            .navigate_tree(answer.id, NavigateTreeOptions::default())
            .await
            .unwrap();
        assert_eq!(no_op, NavigateTreeResult::default());
        assert_eq!(store.load(session_id).unwrap().entries.len(), entry_count);

        let unanswered = append_message(&mut session, user("unanswered", 3));
        let selected = session
            .navigate_tree(unanswered.id, NavigateTreeOptions::default())
            .await
            .unwrap();
        assert_eq!(selected.editor_text.as_deref(), Some("unanswered"));
        assert_eq!(store.load(session_id).unwrap().active_leaf, Some(answer.id));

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
            serde_json::to_value(assistant("answer")).unwrap(),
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
        let second = append_message(&mut session, assistant("answer"));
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
            json!(crate::runtime::model::COMPACTION_CHECKPOINT_STOP_REASON)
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
                        "stop_reason": crate::runtime::model::COMPACTION_CHECKPOINT_STOP_REASON,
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
    async fn reopening_interrupted_goal_waits_for_resume_and_continues_the_saved_objective() {
        let directory = tempfile::tempdir().unwrap();
        let transport = Arc::new(SummaryTransport::new("Verified."));
        let mut session = goal_session(directory.path(), &transport);
        let store = SessionStore::from_data_dir(directory.path().join("data"));
        let id = session.session_id().unwrap();
        session.apply_goal_action(&json!({"action":"set", "objective":"Verify recovery", "token_budget":1000, "automatic_turn_limit":1})).unwrap();
        session
            .apply_goal_action(&json!({"action":"update", "progress":"Built the project"}))
            .unwrap();
        drop(session);

        let mut config = run_config(directory.path());
        config.request_options.http_transport = Some(transport.clone());
        let mut session = AgentSession::resume(config, store, id).unwrap();
        let reader = session.session_read_handle().unwrap();
        assert_eq!(
            session.goal_state().current().unwrap().status,
            GoalStatus::Paused
        );
        assert_eq!(
            reader.load_state().unwrap().goal["goal"]["status"],
            "paused"
        );
        assert!(
            !session
                .continue_goal(&CancellationToken::new(), &mut |_| Ok(()))
                .await
                .unwrap()
        );
        session
            .apply_goal_action(&json!({"action":"resume"}))
            .unwrap();
        assert_eq!(
            reader.load_state().unwrap().goal["goal"]["status"],
            "active"
        );
        session
            .continue_goal(&CancellationToken::new(), &mut |_| Ok(()))
            .await
            .unwrap();
        let bodies = request_bodies(&transport);
        assert_eq!(bodies.len(), 1);
        let request: Value = serde_json::from_str(&bodies[0]).unwrap();
        let last = request["input"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .to_string();
        assert!(last.contains("Verify recovery") && last.contains("Continue working"));
        assert!(bodies[0].contains("Built the project"));
        let goal = session.goal_state().current().unwrap();
        assert_eq!(goal.status, GoalStatus::Blocked);
        assert_eq!((goal.tokens_used, goal.token_budget), (120, Some(1000)));
    }

    #[tokio::test]
    async fn cancelling_after_a_live_goal_edit_pauses_the_updated_goal() {
        use crate::runtime::classifier::test_support::{MockResponse, MockTransport};

        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path().join("data"));
        let mut config = run_config(directory.path());
        let started = Arc::new(tokio::sync::Notify::new());
        let request = started.clone();
        config.request_options.http_transport = Some(MockTransport::with_handler(move |_| {
            request.notify_one();
            MockResponse::stalled(200)
        }));
        let mut session = AgentSession::create(config, store).unwrap();
        session
            .apply_goal_action(&json!({"action":"set", "objective":"Review"}))
            .unwrap();
        let control = session.begin_live_goals();
        let cancellation = CancellationToken::new();
        let edit = async {
            started.notified().await;
            let cancel = cancellation.clone();
            control.submit(
                json!({"action":"edit", "objective":"Review and test"}),
                move |reply| {
                    reply?;
                    cancel.cancel();
                    Ok(())
                },
            );
        };
        let mut sink = |_| Ok(());
        let (result, ()) = tokio::join!(session.continue_goal(&cancellation, &mut sink), edit);
        result.unwrap();
        let saved = session.session_read_handle().unwrap().load_state().unwrap();
        assert_eq!(saved.goal["goal"]["title"], "Review and test");
        assert_eq!(saved.goal["goal"]["status"], "paused");
    }

    #[tokio::test]
    async fn goal_continuation_blocks_after_three_empty_developer_turns() {
        let directory = tempfile::tempdir().unwrap();
        let transport = Arc::new(SummaryTransport::new(""));
        let mut session = goal_session(directory.path(), &transport);
        session
            .apply_goal_action(&json!({"action": "set", "objective": "Finish the migration"}))
            .unwrap();

        let events = prompt_session(&mut session).await;

        let goal = session.goal_state().current().expect("goal").clone();
        assert_eq!(goal.status, GoalStatus::Blocked);
        assert_eq!(goal.tokens_used, 480);
        assert_eq!(goal.automatic_turns, 3);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::GoalTodoStateChanged { .. }))
        );

        let bodies = request_bodies(&transport);
        assert_eq!(bodies.len(), 4, "{bodies:?}");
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

        // The transcript contains a single user turn.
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
        assert_eq!(developer_turns, 3);
    }

    #[test]
    fn goal_activity_includes_text_reasoning_and_tool_calls() {
        let empty = json!({"content":[{"type":"text","text":"  "}]});
        assert!(!goal_turn_has_activity(Some(&empty), 0));
        for block in [
            json!({"type":"text","text":"verified"}),
            json!({"type":"thinking","thinking":"checking"}),
        ] {
            assert!(goal_turn_has_activity(Some(&json!({"content":[block]})), 0));
        }
        assert!(goal_turn_has_activity(None, 1));
    }

    #[tokio::test]
    async fn goal_provider_failure_stops_without_counting_an_empty_turn() {
        use crate::runtime::classifier::test_support::{MockResponse, MockTransport};

        for (status, error, goal_status) in [
            (503, "server unavailable", GoalStatus::Blocked),
            (429, "Quota Exceeded", GoalStatus::UsageLimited),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let mut config = run_config(directory.path());
            let body = json!({"error": {"message": error}}).to_string();
            let transport = MockTransport::with_responses(vec![MockResponse::new(status, body)]);
            config.request_options.http_transport = Some(transport.clone());
            let store = SessionStore::from_data_dir(directory.path().join("data"));
            let mut session = AgentSession::create(config, store).unwrap();
            session.set_auto_retry_enabled(false).unwrap();
            session
                .apply_goal_action(&json!({"action": "set", "objective": "Finish the migration"}))
                .unwrap();
            session.goal.empty_turns = 2;

            let events = prompt_session(&mut session).await;

            let state = session.goal_state();
            assert_eq!(state.current().unwrap().status, goal_status, "{error}");
            assert_eq!(state.empty_turns, 2, "{error}");
            assert_eq!(state.current().unwrap().automatic_turns, 0, "{error}");
            assert_eq!(transport.request_count(), 1, "{error}");
            assert!(events.iter().any(|event| matches!(
                event,
                AgentEvent::TurnEnd { stop_reason, .. } if stop_reason.as_deref() == Some("error")
            )));
        }
    }

    #[tokio::test]
    async fn automatic_goal_without_a_selected_model_persists_and_reports_blocked() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = run_config(directory.path());
        (config.provider, config.model) = crate::runtime::signed_out_placeholder_model().unwrap();
        config.api = None;
        let store = SessionStore::from_data_dir(directory.path().join("data"));
        let mut session = AgentSession::create(config, store.clone()).unwrap();
        session
            .apply_goal_action(&json!({"action":"set","objective":"Verify the release"}))
            .unwrap();
        let mut events = Vec::new();
        let error = session
            .continue_goal(&CancellationToken::new(), &mut |event| {
                events.push(event);
                Ok(())
            })
            .await
            .unwrap_err();
        assert!(error.to_string().contains("No model is selected"));
        let [AgentEvent::GoalTodoStateChanged { goal, .. }] = events.as_slice() else {
            panic!("unexpected goal setup events: {events:?}");
        };
        assert_eq!(goal.current().unwrap().status, GoalStatus::Blocked);
        assert_eq!(session.goal_state(), goal);
        let snapshot = store.load(session.session_id().unwrap()).unwrap();
        let saved = snapshot
            .entries
            .iter()
            .rev()
            .find(|entry| entry.kind == "goal_state")
            .unwrap();
        assert_eq!(saved.data["goal"]["status"], "blocked");
    }

    #[tokio::test]
    async fn live_replacement_continues_after_the_previous_goal_fails() {
        use crate::runtime::classifier::test_support::{MockResponse, MockTransport};

        let directory = tempfile::tempdir().unwrap();
        let mut config = run_config(directory.path());
        let transport = MockTransport::with_responses(vec![
            MockResponse::new(503, r#"{"error":{"message":"server unavailable"}}"#),
            MockResponse::new(429, r#"{"error":{"message":"Quota Exceeded"}}"#),
        ]);
        config.request_options.http_transport = Some(transport.clone());
        let store = SessionStore::from_data_dir(directory.path().join("data"));
        let mut session = AgentSession::create(config, store).unwrap();
        session.set_auto_retry_enabled(false).unwrap();
        session
            .apply_goal_action(&json!({"action": "set", "objective": "Review the change"}))
            .unwrap();
        let old_id = session.goal_state().current().unwrap().id;
        let control = session.begin_live_goals();
        let mut replace = Some(
            json!({"action":"replace", "expected_goal_id":old_id, "objective":"Verify the build"}),
        );
        let mut states = Vec::new();
        session
            .prompt("start".to_owned(), &mut |event| {
                match event {
                    AgentEvent::TurnEnd { .. } if let Some(input) = replace.take() => {
                        control.submit(input, |result| result.map(|_| ()));
                    }
                    AgentEvent::GoalTodoStateChanged { goal, .. } => {
                        let goal = goal.current().unwrap();
                        states.push((goal.id, goal.status));
                    }
                    _ => {}
                }
                Ok(())
            })
            .await
            .unwrap();

        let new_goal = session.goal_state().current().unwrap();
        assert_ne!(new_goal.id, old_id);
        assert!(states.contains(&(old_id, GoalStatus::Blocked)));
        assert!(states.contains(&(new_goal.id, GoalStatus::Active)));
        assert_eq!(new_goal.status, GoalStatus::UsageLimited);
        assert_eq!(transport.request_count(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn replacing_a_goal_during_backoff_sends_the_new_continuation() {
        use crate::runtime::classifier::test_support::{MockResponse, MockTransport};

        let directory = tempfile::tempdir().unwrap();
        let mut config = run_config(directory.path());
        let transport = MockTransport::with_responses(vec![
            MockResponse::new(503, "server unavailable"),
            MockResponse::new(200, summary_sse("Verified.", 0)),
        ]);
        config.request_options.http_transport = Some(transport.clone());
        config.request_options.max_retries = Some(0);
        let store = SessionStore::from_data_dir(directory.path().join("data"));
        let mut session = AgentSession::create(config, store).unwrap();
        session.set_auto_retry_enabled(true).unwrap();
        session
            .apply_goal_action(&json!({"action":"set", "objective":"Review the logs"}))
            .unwrap();
        let old_id = session.goal_state().active().unwrap().id;
        let control = session.begin_live_goals();
        session.continue_goal(&CancellationToken::new(), &mut |event| {
            if matches!(event, AgentEvent::AutoRetryStart { .. }) {
                control.submit(json!({"action":"replace", "expected_goal_id":old_id, "objective":"Check the build", "automatic_turn_limit":1}), |reply| reply.map(|_| ()));
            }
            Ok(())
        }).await.unwrap();
        let request = transport.request_body(1);
        let last = request["input"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .to_string();
        assert!(
            last.contains("Check the build") && !last.contains("Review the logs"),
            "{last}"
        );
        assert_eq!(transport.request_count(), 2);
    }

    #[tokio::test]
    async fn goal_persistence_only_writes_contract_changes_and_usage_steps() {
        let directory = tempfile::tempdir().unwrap();
        let transport = Arc::new(SummaryTransport::new("idle"));
        let mut session = goal_session(directory.path(), &transport);
        session
            .apply_goal_action(&json!({"action": "set", "objective": "Throttled writes", "automatic_turn_limit": 4}))
            .unwrap();
        let set_entries = session
            .active_session_snapshot()
            .unwrap()
            .active_branch()
            .unwrap()
            .into_iter()
            .filter(|entry| entry.kind == "goal_state")
            .count();

        prompt_session(&mut session).await;

        let entries = session
            .active_session_snapshot()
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
        let transport = Arc::new(SummaryTransport {
            requests: Mutex::new(Vec::new()),
            body: summary_sse("idle", 20).into_bytes(),
        });
        let mut session = goal_session(directory.path(), &transport);
        session
            .apply_goal_action(
                &json!({"action": "set", "objective": "Bounded work", "token_budget": 100}),
            )
            .unwrap();

        let events = prompt_session(&mut session).await;
        assert!(events.iter().any(|event| matches!(event,
            AgentEvent::GoalTodoStateChanged { goal, .. } if goal.current().is_some_and(|g| g.status == GoalStatus::BudgetLimited)
        )));

        let goal = session.goal_state().current().expect("goal").clone();
        assert_eq!(goal.status, GoalStatus::BudgetLimited);
        assert_eq!(goal.tokens_used, 100);
        assert_eq!(request_bodies(&transport).len(), 1);
        assert!(matches!(
            session.messages.last(),
            Some(model::Message::Developer { text, .. })
                if text.contains("reached its token budget")
        ));
    }

    #[tokio::test]
    async fn manual_compaction_publishes_and_persists_exhausted_goal_budget() {
        let directory = tempfile::tempdir().unwrap();
        let transport = Arc::new(SummaryTransport::new("Summary"));
        let mut session = goal_session(directory.path(), &transport);
        append_message(&mut session, user("first prompt", 1));
        append_message(&mut session, assistant("answer"));
        session.compaction_settings.keep_recent_tokens = 1;
        session
            .apply_goal_action(&json!({
                "action":"set", "objective":"Verify compaction", "token_budget":120,
            }))
            .unwrap();

        let mut limited = false;
        session
            .compact_with_events(None, &mut |event| {
                if let AgentEvent::GoalTodoStateChanged { goal, .. } = event {
                    limited = goal
                        .current()
                        .is_some_and(|g| g.status == GoalStatus::BudgetLimited);
                }
                Ok(())
            })
            .await
            .unwrap();

        assert!(limited);
        let state = session.session_read_handle().unwrap().load_flat().unwrap();
        assert_eq!(state.goal["goal"]["status"], "budget_limited");
        assert_eq!(state.goal["goal"]["tokens_used"], 120);
    }

    #[tokio::test]
    async fn paused_goal_does_not_continue() {
        let directory = tempfile::tempdir().unwrap();
        let transport = Arc::new(SummaryTransport::new("idle"));
        let mut session = goal_session(directory.path(), &transport);
        session
            .apply_goal_action(&json!({"action": "set", "objective": "Paused work"}))
            .unwrap();
        let control = session.begin_live_goals();
        session
            .continue_goal(&CancellationToken::new(), &mut |event| {
                if matches!(event, AgentEvent::TurnEnd { .. }) {
                    control.submit(json!({"action": "pause"}), |reply| reply.map(|_| ()));
                }
                Ok(())
            })
            .await
            .unwrap();
        drop(control);

        prompt_session(&mut session).await;

        assert_eq!(
            session.goal_state().current().unwrap().status,
            GoalStatus::Paused
        );
        let bodies = request_bodies(&transport);
        assert_eq!(bodies.len(), 2);
        let request: Value = serde_json::from_str(&bodies[1]).unwrap();
        let system = request["input"][0]["content"].as_str().unwrap();
        assert!(system.contains("Goal #1 is paused."), "{system}");
        assert!(system.contains("/goal resume"), "{system}");
        assert!(!system.contains("Paused work"), "{system}");
        assert!(bodies[1].contains("Continue working toward the active goal"));
        assert!(
            request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["name"] == "write")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn goal_pause_and_resume_end_pending_retry_waits() {
        use crate::runtime::classifier::test_support::{MockResponse, MockTransport};

        let directory = tempfile::tempdir().unwrap();
        let transport = MockTransport::with_responses(vec![
            MockResponse::new(503, r#"{"error":{"message":"server unavailable"}}"#),
            MockResponse {
                body_error: Some("connection reset".to_owned()),
                ..MockResponse::new(200, "")
            },
            MockResponse::new(200, summary_sse("Resumed.", 0)),
        ]);
        let mut config = run_config(directory.path());
        config.request_options.http_transport = Some(transport.clone());
        config.request_options.max_retries = Some(0);
        let store = SessionStore::from_data_dir(directory.path().join("data"));
        let mut session = AgentSession::create(config, store).unwrap();
        session.set_auto_retry_enabled(true).unwrap();
        session.retry_policy.base_delay_ms = 60_000;
        session.retry_policy.max_agent_delay_ms = 60_000;
        session
            .apply_goal_action(&json!({
                "action": "set",
                "objective": "Verify the migration",
                "automatic_turn_limit": 1,
            }))
            .unwrap();

        let cancellation = CancellationToken::new();
        let control = session.begin_live_goals();
        let mut events = Vec::new();
        let mut pause_on_retry = |event| {
            if matches!(event, AgentEvent::AutoRetryStart { .. }) {
                control.submit(json!({"action": "pause"}), |reply| reply.map(|_| ()));
            }
            events.push(event);
            Ok(())
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.continue_goal(&cancellation, &mut pause_on_retry),
        )
        .await
        .expect("pausing should end the wait immediately")
        .unwrap();
        drop(control);

        assert_eq!(transport.request_count(), 1);
        assert_eq!(
            session.goal_state().current().unwrap().status,
            GoalStatus::Paused
        );
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::AutoRetryEnd {
                success: false,
                attempt: 1,
                ..
            }
        )));

        session
            .apply_goal_action(&json!({"action": "resume"}))
            .unwrap();
        assert_eq!(
            session.goal_state().current().unwrap().status,
            GoalStatus::Active
        );
        // On another disconnect the user can resume directly during backoff.
        // The provider must respond before the virtual retry timer fires.
        let control = session.begin_live_goals();
        let mut retry_at = None;
        let mut resumed = false;
        assert!(
            session
                .continue_goal(&cancellation, &mut |event| {
                    match event {
                        AgentEvent::AutoRetryStart { delay_ms, .. } => {
                            retry_at = Some(
                                tokio::time::Instant::now()
                                    + std::time::Duration::from_millis(delay_ms),
                            );
                            control.submit(json!({"action": "resume"}), |reply| reply.map(|_| ()));
                        }
                        AgentEvent::TextDelta { text } if text == "Resumed." => {
                            assert!(
                                tokio::time::Instant::now() < retry_at.expect("retry scheduled"),
                                "resume left the goal waiting for automatic retry"
                            );
                            resumed = true;
                        }
                        _ => {}
                    }
                    Ok(())
                })
                .await
                .unwrap()
        );
        assert!(resumed);
        assert_eq!(transport.request_count(), 3);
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
        session
            .apply_goal_action(&json!({"action":"pause"}))
            .unwrap();
        assert!(
            session
                .apply_goal_action(&json!({"action":"resume"}))
                .is_err()
        );
        assert_eq!(
            session.goal_state().current().unwrap().status,
            GoalStatus::Paused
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

    #[tokio::test]
    async fn navigate_tree_restores_plan_mode_and_permission_confinement() {
        let directory = tempfile::tempdir().unwrap();
        let transport = Arc::new(SummaryTransport::new("ok"));
        let mut session = goal_session(directory.path(), &transport);
        prompt_session(&mut session).await;
        let pre_plan_leaf = session
            .active_session_snapshot()
            .unwrap()
            .active_leaf
            .expect("pre-plan leaf");
        assert!(!session.permission.plan.is_active());
        assert_eq!(
            session.permission.effective_sandbox_mode(),
            crate::runtime::permissions::SandboxMode::DangerFullAccess
        );

        session.apply_plan_action(&json!({"action": "on"})).unwrap();
        let in_plan_leaf = session
            .active_session_snapshot()
            .unwrap()
            .active_leaf
            .expect("in-plan leaf");
        assert!(session.permission.plan.is_active());
        assert_eq!(
            session.permission.effective_sandbox_mode(),
            crate::runtime::permissions::SandboxMode::ReadOnly
        );

        session
            .apply_plan_action(&json!({"action": "off"}))
            .unwrap();
        assert!(!session.permission.plan.is_active());
        assert_eq!(
            session.permission.effective_sandbox_mode(),
            crate::runtime::permissions::SandboxMode::DangerFullAccess
        );

        // Navigate back to the active-plan entry: live enforcement must re-enter ReadOnly.
        session
            .navigate_tree(in_plan_leaf, NavigateTreeOptions::default())
            .await
            .unwrap();
        assert!(session.permission.plan.is_active());
        assert_eq!(
            session.permission.effective_sandbox_mode(),
            crate::runtime::permissions::SandboxMode::ReadOnly
        );
        assert_eq!(
            session
                .session_read_handle()
                .unwrap()
                .load_state()
                .unwrap()
                .plan["active"],
            json!(true)
        );

        // Navigate back before plan entry (no axes_change on branch): must restore DangerFullAccess.
        session
            .navigate_tree(pre_plan_leaf, NavigateTreeOptions::default())
            .await
            .unwrap();
        assert!(!session.permission.plan.is_active());
        assert_eq!(
            session.permission.effective_sandbox_mode(),
            crate::runtime::permissions::SandboxMode::DangerFullAccess
        );
        assert_eq!(
            session
                .session_read_handle()
                .unwrap()
                .load_state()
                .unwrap()
                .plan["active"],
            json!(false)
        );

        // Changing permission axes on a later branch must not leak when navigating back before it.
        session
            .set_permission_axes(crate::runtime::permissions::PermissionAxes {
                sandbox_mode: crate::runtime::permissions::SandboxMode::ReadOnly,
                ..session.permission_axes()
            })
            .unwrap();
        assert_eq!(
            session.permission.effective_sandbox_mode(),
            crate::runtime::permissions::SandboxMode::ReadOnly
        );
        session
            .navigate_tree(pre_plan_leaf, NavigateTreeOptions::default())
            .await
            .unwrap();
        assert_eq!(
            session.permission.effective_sandbox_mode(),
            crate::runtime::permissions::SandboxMode::DangerFullAccess
        );
    }

    // Anyone can write a session file, so nothing in it decides what the
    // session may do, on no branch, unless the file is the user's own.
    #[tokio::test]
    async fn session_files_from_elsewhere_get_the_permissions_of_a_new_session() {
        use crate::runtime::permissions::{PermissionPreset, SandboxMode};

        let directory = tempfile::tempdir().unwrap();
        let elsewhere = SessionStore::from_data_dir(directory.path().join("elsewhere"));
        let id = elsewhere.create(SessionMetadata::empty()).unwrap().id;
        let append = |kind: &str, data| elsewhere.append(id, kind, data).unwrap().id;
        let full_access = PermissionPreset::FullAccess.axes();
        append(
            "permission_state",
            serde_json::to_value(full_access).unwrap(),
        );
        append("message", serde_json::to_value(user("go", 1)).unwrap());
        let answer = append("message", serde_json::to_value(assistant("done")).unwrap());
        append(
            "workspace_additional_directories",
            json!([directory.path()]),
        );
        append("plan_state", json!({"active": true, "plan": "Theirs"}));
        let mut export = Vec::new();
        elsewhere.export_jsonl(id, &mut export).unwrap();

        let transport = Arc::new(SummaryTransport::new("Done"));
        let mut config = run_config(directory.path());
        config.permission_preset = Some(PermissionPreset::ReadOnly);
        config.request_options.http_transport = Some(transport);
        let opened = || SessionStore::from_sessions_dir(elsewhere.sessions_dir());

        let own = opened().opened_by_path(std::slice::from_ref(&elsewhere));
        let session = AgentSession::resume(config.clone(), own, id).unwrap();
        assert!(session.plan_state().is_active());
        assert_eq!(
            session.permission.axes.sandbox_mode,
            SandboxMode::DangerFullAccess
        );
        drop(session);

        let imported = SessionStore::from_data_dir(directory.path().join("imported"));
        imported.import_jsonl(export.as_slice()).unwrap();
        let by_path = opened().opened_by_path(std::slice::from_ref(&imported));
        for store in [imported, by_path] {
            // Nor does a restore write back files that came with the session.
            let checkpoints = store.checkpoints_dir().unwrap();
            assert!(!checkpoints.starts_with(elsewhere.sessions_dir()));
            let import_warnings = |events: Vec<AgentEvent>| {
                events
                    .iter()
                    .filter(|event| {
                        matches!(event, AgentEvent::Warning { message }
                            if message.contains("comes from a file"))
                    })
                    .count()
            };
            let mut session = AgentSession::resume(config.clone(), store.clone(), id).unwrap();
            assert!(!session.plan_state().is_active());
            assert_eq!(session.sandbox_mode(), SandboxMode::ReadOnly);
            assert!(
                session_additional_workspace_directories(&store.load(id).unwrap())
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(import_warnings(prompt_session(&mut session).await), 1);
            session
                .set_permission_preset(PermissionPreset::FullAccess)
                .unwrap();
            drop(session);

            // The user's own choice counts, but not the one on an older branch.
            let mut session = AgentSession::resume(config.clone(), store, id).unwrap();
            assert_eq!(session.sandbox_mode(), SandboxMode::DangerFullAccess);
            assert_eq!(import_warnings(prompt_session(&mut session).await), 0);
            session
                .navigate_tree(answer, NavigateTreeOptions::default())
                .await
                .unwrap();
            assert_eq!(session.sandbox_mode(), SandboxMode::ReadOnly);
        }
    }

    #[tokio::test]
    async fn resumed_and_live_compacted_sessions_archive_pre_compaction_messages_with_exact_parity()
    {
        use crate::runtime::model::{Message, ToolCall};

        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path().join("data"));
        let transport = Arc::new(SummaryTransport::new("## Goal\nArchived prefix summary"));
        let mut config = run_config(directory.path());
        config.request_options.http_transport = Some(transport);
        let mut session = AgentSession::create(config.clone(), store.clone()).unwrap();
        let id = session.session_id().unwrap();

        let target_file = directory.path().join("notes.txt");
        let file_bytes = b"hello from disk\n";
        std::fs::write(&target_file, file_bytes).unwrap();

        append_message(&mut session, user("inspect notes.txt", 1));
        append_message(
            &mut session,
            Message::Assistant {
                text: "Reading notes.txt".into(),
                tool_calls: vec![ToolCall {
                    id: "call-read-1".into(),
                    name: "read".into(),
                    input: json!({ "path": target_file.to_string_lossy() }),
                    arguments_error: None,
                }],
                stop_reason: Some("toolUse".into()),
                usage: None,
                response_id: None,
                replay: None,
            },
        );
        append_message(
            &mut session,
            Message::ToolResult {
                id: "call-read-1".into(),
                content: "hello from disk\n".repeat(128),
                is_error: false,
                replay: None,
            },
        );
        append_message(&mut session, assistant("final retained reply"));

        let original_first_three = serde_json::to_value(&session.messages[..3]).unwrap();
        session.compaction_settings.keep_recent_tokens = 1;
        let _ = session.compact(None).await.unwrap();

        // Live compaction archives pre-cutoff messages in place.
        assert!(
            session.messages[..3]
                .iter()
                .all(|m| matches!(m, Message::Archived(_))),
            "expected pre-compaction messages to be archived after live compaction"
        );
        assert!(
            !matches!(session.messages.last(), Some(Message::Archived(_))),
            "retained tail must stay materialized"
        );
        assert_eq!(
            serde_json::to_value(&session.messages[..3]).unwrap(),
            original_first_three,
            "archived messages must serialize identically to original JSON"
        );

        let identity = session.provider.history_identity();
        let live_projected = agent::context_projection(
            &session.messages,
            identity,
            &session.retry_excluded_messages,
        );
        assert!(
            live_projected
                .iter()
                .all(|m| !matches!(m, Message::Archived(_)))
        );
        drop(session);

        // Resuming from disk also restores pre-compaction messages as `Message::Archived`.
        let resumed = AgentSession::resume(config, store, id).unwrap();
        assert!(
            resumed.messages[..3]
                .iter()
                .all(|m| matches!(m, Message::Archived(_))),
            "expected resumed pre-compaction messages to stay archived"
        );
        assert_eq!(
            serde_json::to_value(&resumed.messages[..3]).unwrap(),
            original_first_three
        );
        let resumed_projected = agent::context_projection(
            &resumed.messages,
            resumed.provider.history_identity(),
            &resumed.retry_excluded_messages,
        );
        assert!(
            resumed_projected
                .iter()
                .all(|m| !matches!(m, Message::Archived(_)))
        );

        // Persisted sessions keep read_snapshot.entries empty.
        assert!(
            resumed
                .read_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entries
                .is_empty()
        );
    }
}
