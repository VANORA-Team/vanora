//! Session-file persistence: lazy session files, entry appends, and
//! decoding a persisted branch back into runtime state.

use super::*;

#[derive(Clone)]
pub(crate) struct Persistence {
    pub(crate) store: SessionStore,
    /// A file opened by path can live outside the configured session directory.
    /// In that case only this session continues writing to `store`.
    pub(crate) opened_by_path: bool,
    pub(crate) id: SessionId,
    /// Whether the session file exists. New sessions keep their header and
    /// setup entries in `read_snapshot` until the first user or assistant
    /// message, matching Pi's lazy session files.
    pub(crate) persisted: Arc<AtomicBool>,
    /// The session file this handle wrote with its last append. `read_snapshot`
    /// is current only while the file still has exactly this state.
    pub(crate) appended: Arc<Mutex<Option<AppendedSnapshotState>>>,
    writer: Arc<Mutex<std::sync::Weak<crate::runtime::storage::transcript::SessionWriter>>>,
    #[cfg(test)]
    pub(crate) loads: Arc<AtomicUsize>,
}

/// File state produced by one append, used to reuse `read_snapshot` while it is
/// still the newest write to the session file.
#[derive(Clone, Copy)]
pub(crate) struct AppendedSnapshotState {
    pub(crate) len: u64,
    pub(crate) modified: Option<SystemTime>,
    #[cfg(unix)]
    pub(crate) dev: u64,
    #[cfg(unix)]
    pub(crate) ino: u64,
    pub(crate) entry_count: usize,
    pub(crate) active_leaf: Option<EntryId>,
}

impl Persistence {
    pub(crate) fn pending(store: SessionStore, id: SessionId) -> Self {
        Self {
            store,
            opened_by_path: false,
            id,
            persisted: Arc::new(AtomicBool::new(false)),
            appended: Arc::new(Mutex::new(None)),
            writer: Arc::default(),
            #[cfg(test)]
            loads: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub(crate) fn existing(store: SessionStore, id: SessionId) -> Self {
        Self {
            store,
            opened_by_path: false,
            id,
            persisted: Arc::new(AtomicBool::new(true)),
            appended: Arc::new(Mutex::new(None)),
            writer: Arc::default(),
            #[cfg(test)]
            loads: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub(crate) fn is_persisted(&self) -> bool {
        self.persisted.load(Ordering::Acquire)
    }

    pub(crate) fn acquire_writer(
        &self,
    ) -> Result<Arc<crate::runtime::storage::transcript::SessionWriter>> {
        let mut state = self
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(writer) = state.upgrade() {
            return Ok(writer);
        }
        let writer = Arc::new(self.store.try_session_writer(self.id)?);
        *state = Arc::downgrade(&writer);
        Ok(writer)
    }

    pub(crate) fn snapshot(
        &self,
        read_snapshot: &Arc<Mutex<crate::runtime::storage::transcript::SessionSnapshot>>,
    ) -> Result<crate::runtime::storage::transcript::SessionSnapshot> {
        if self.is_persisted() {
            #[cfg(test)]
            self.loads.fetch_add(1, Ordering::Relaxed);
            return Ok(self.store.load(self.id)?);
        }
        Ok(read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone())
    }

    /// Whether the on-disk `index` still matches the file state last written or
    /// loaded by this session runtime.
    pub(crate) fn matches_index(
        &self,
        index: &crate::runtime::storage::transcript::index::IndexedSession,
    ) -> bool {
        let Some(appended) = self
            .appended
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .copied()
        else {
            return false;
        };
        if index.entries.len() != appended.entry_count || index.active_leaf != appended.active_leaf
        {
            return false;
        }
        let Ok(metadata) = std::fs::metadata(self.store.session_path(self.id)) else {
            return false;
        };
        #[cfg(unix)]
        let same_inode = {
            use std::os::unix::fs::MetadataExt as _;
            metadata.dev() == appended.dev && metadata.ino() == appended.ino
        };
        #[cfg(not(unix))]
        let same_inode = true;
        same_inode
            && metadata.len() == appended.len
            && metadata.modified().ok() == appended.modified
    }

    /// Record the entry count and leaf cursor observed for the current session
    /// file without keeping the full `SessionEntry` DOM vector in RAM.
    pub(crate) fn remember_index(&self, entry_count: usize, active_leaf: Option<EntryId>) {
        let Ok(metadata) = std::fs::metadata(self.store.session_path(self.id)) else {
            return;
        };
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt as _;
        *self
            .appended
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(AppendedSnapshotState {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            dev: metadata.dev(),
            #[cfg(unix)]
            ino: metadata.ino(),
            entry_count,
            active_leaf,
        });
    }

    #[cfg(test)]
    pub(crate) fn load_count(&self) -> usize {
        self.loads.load(Ordering::Relaxed)
    }

    pub(crate) fn append(
        &self,
        read_snapshot: &Arc<Mutex<crate::runtime::storage::transcript::SessionSnapshot>>,
        kind: impl Into<String>,
        data: Value,
        persist_now: bool,
    ) -> Result<crate::runtime::storage::transcript::SessionEntry> {
        let _writer = self.acquire_writer()?;
        if !self.is_persisted() {
            let mut snapshot = read_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // A frontend can save the draft while this append waits for
            // the snapshot lock. Continue as a saved-session append then.
            if !self.is_persisted() {
                let entry = push_session_entry(&mut snapshot, kind, data);
                if persist_now {
                    if let Err(error) = self.store.create_snapshot(&snapshot) {
                        snapshot.entries.pop();
                        snapshot.active_leaf = entry.parent_id;
                        return Err(error.into());
                    }
                    let entry_count = snapshot.entries.len();
                    let active_leaf = snapshot.active_leaf;
                    // Persisted sessions read history via `SessionStore::load_index`;
                    // keep only header metadata and active leaf on `read_snapshot`.
                    snapshot.entries.clear();
                    snapshot.entries.shrink_to_fit();
                    self.persisted.store(true, Ordering::Release);
                    drop(snapshot);
                    self.remember_index(entry_count, active_leaf);
                }
                return Ok(entry);
            }
        }

        // Keep `read_snapshot` locked across the write so concurrent appends
        // from this runtime update `active_leaf` and `appended` in file order.
        let mut local = read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let AppendedSessionEntry { entry, index } =
            self.store.append_with_index(self.id, kind, data)?;
        local.active_leaf = Some(entry.id);
        if !local.entries.is_empty() {
            local.entries.clear();
            local.entries.shrink_to_fit();
        }
        self.remember_index(index + 1, Some(entry.id));
        Ok(entry)
    }

    /// Append a bookkeeping record, such as a background subagent's token
    /// usage, to the saved session this handle names, from outside the turn
    /// that owns the session.
    ///
    /// Updates the tracked on-disk leaf and entry count while this session
    /// still owns the same ID so `reload_if_changed_elsewhere` does not mistake
    /// our own bookkeeping record for an external writer's edit.
    pub(crate) fn append_bookkeeping(
        &self,
        read_snapshot: &Arc<Mutex<crate::runtime::storage::transcript::SessionSnapshot>>,
        kind: impl Into<String>,
        data: Value,
    ) -> Result<()> {
        let _writer = self.acquire_writer()?;
        let mut local = read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if local.id != self.id {
            drop(local);
            self.store.append(self.id, kind, data)?;
            return Ok(());
        }
        if !self.is_persisted() {
            push_session_entry(&mut local, kind, data);
            return Ok(());
        }
        let AppendedSessionEntry { entry, index } =
            self.store.append_with_index(self.id, kind, data)?;
        local.active_leaf = Some(entry.id);
        if !local.entries.is_empty() {
            local.entries.clear();
            local.entries.shrink_to_fit();
        }
        self.remember_index(index + 1, Some(entry.id));
        Ok(())
    }
}

pub(crate) fn persist_pending_snapshot(
    store: &SessionStore,
    persisted: &AtomicBool,
    read_snapshot: &Mutex<crate::runtime::storage::transcript::SessionSnapshot>,
) -> Result<()> {
    if persisted.load(Ordering::Acquire) {
        return Ok(());
    }
    let mut snapshot = read_snapshot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !persisted.load(Ordering::Acquire) {
        store.create_snapshot(&snapshot)?;
        snapshot.entries.clear();
        snapshot.entries.shrink_to_fit();
        persisted.store(true, Ordering::Release);
    }
    Ok(())
}

pub(crate) fn session_metadata(
    provider: &provider::ProviderClient,
    defaults: SessionDefaults,
    parent_session: Option<&str>,
    working_directory: &Path,
) -> SessionMetadata {
    session_metadata_with_project(provider, defaults, parent_session, working_directory, None)
}

pub(crate) fn session_metadata_with_project(
    provider: &provider::ProviderClient,
    defaults: SessionDefaults,
    parent_session: Option<&str>,
    working_directory: &Path,
    project_id: Option<&str>,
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
    if let Some(project_id) = project_id {
        metadata["projectId"] = Value::String(project_id.to_owned());
    }
    SessionMetadata::new(metadata)
}

/// The Project a session belongs to, from the header.
pub fn session_project_id(snapshot: &SessionSnapshot) -> Option<String> {
    snapshot
        .metadata
        .0
        .get("projectId")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .map(str::to_owned)
}

/// Return the extra workspace roots recorded for the active session branch.
pub fn session_additional_workspace_directories(
    snapshot: &SessionSnapshot,
) -> Result<Vec<PathBuf>> {
    snapshot
        .active_branch()?
        .into_iter()
        .rev()
        .find(|entry| entry.kind == "workspace_additional_directories")
        .map(|entry| serde_json::from_value(entry.data.clone()).map_err(Into::into))
        .unwrap_or_else(|| Ok(Vec::new()))
}

pub(crate) fn session_additional_workspace_directories_indexed(
    store: &SessionStore,
    id: SessionId,
) -> Result<Vec<PathBuf>> {
    use crate::runtime::storage::transcript::index::{IndexedEntryDigest, read_entries_at_offsets};
    let mut result: Option<Result<Vec<PathBuf>>> = None;
    store.with_indexed_session(id, |index, file, path| {
        let work = (|| -> Result<Vec<PathBuf>> {
            let branch = index.active_branch_indices()?;
            let Some(last_idx) = branch.into_iter().rev().find(|&idx| {
                matches!(
                    index.entries[idx as usize].digest,
                    IndexedEntryDigest::WorkspaceAdditionalDirectories
                )
            }) else {
                return Ok(Vec::new());
            };
            let Some(entry) = read_entries_at_offsets(file, path, index, &[last_idx])?.pop() else {
                return Ok(Vec::new());
            };
            serde_json::from_value(entry.data).map_err(Into::into)
        })();
        result = Some(work);
        Ok(())
    })?;
    result.expect("indexed workspace additional directories read ran")
}

pub fn session_working_directory(snapshot: &SessionSnapshot) -> Option<PathBuf> {
    snapshot.cwd().map(Path::to_path_buf)
}

/// Apply the session's recorded working directory to a resumed run config.
/// Missing metadata keeps the caller's directory and emits a warning.
pub(crate) fn apply_session_working_directory(
    config: &mut RunConfig,
    snapshot: &SessionSnapshot,
    session_id: SessionId,
    explicit_override: bool,
) {
    apply_session_working_directory_cwd(
        config,
        session_working_directory(snapshot),
        session_id,
        explicit_override,
    );
}

pub(crate) fn apply_session_working_directory_cwd(
    config: &mut RunConfig,
    cwd: Option<PathBuf>,
    session_id: SessionId,
    explicit_override: bool,
) {
    if explicit_override {
        return;
    }
    match cwd {
        Some(cwd) => {
            config.agent_project_dir = cwd.join(".vanora/agents");
            config.tool_dir = cwd;
        }
        None => log::warn!(
            "vanora: warning: session {session_id} has no stored working directory; using {}",
            config.tool_dir.display()
        ),
    }
}

pub(crate) fn empty_session_snapshot(
    metadata: SessionMetadata,
) -> crate::runtime::storage::transcript::SessionSnapshot {
    crate::runtime::storage::transcript::SessionSnapshot {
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

/// Field of a response or notification entry that records the permissions the
/// model knows from that point on. Responses say what their request was told
/// and a permission notice says what it announced, so the active branch still
/// answers the question after a resume, a fork or a compaction.
pub(crate) const ANNOUNCED_PERMISSIONS_FIELD: &str = "vanoraPermissions";

/// Append a conversation message to the active branch. Compaction checkpoint
/// envelopes and runtime notifications use Pi's `compaction` and
/// `custom_message` entries. `announced` is recorded with the message if its
/// kind can carry it.
pub(crate) fn append_conversation_message(
    persistence: Option<&Persistence>,
    read_snapshot: &Arc<Mutex<crate::runtime::storage::transcript::SessionSnapshot>>,
    message: &model::Message,
    message_entry_ids: &[EntryId],
    announced: Option<&agent::AnnouncedPermissions>,
) -> Result<crate::runtime::storage::transcript::SessionEntry> {
    if let Some(data) = agent::compaction_entry_data(message, message_entry_ids) {
        return append_session_entry(persistence, read_snapshot, COMPACTION_ENTRY_KIND, data);
    }
    let (kind, mut data) = match message {
        model::Message::Notification { text, display, .. } => (
            "custom_message",
            serde_json::json!({
                "customType": crate::runtime::RUNTIME_NOTIFICATION_TYPE,
                "content": text,
                "display": display,
            }),
        ),
        _ => ("message", serde_json::to_value(message)?),
    };
    if let Some(announced) = announced
        && matches!(
            message,
            model::Message::Assistant { .. } | model::Message::Notification { .. }
        )
    {
        data[ANNOUNCED_PERMISSIONS_FIELD] = serde_json::to_value(announced)?;
    }
    append_session_entry_with_trigger(
        persistence,
        read_snapshot,
        kind,
        data,
        message.starts_conversation(),
    )
}

pub(crate) fn append_session_entry(
    persistence: Option<&Persistence>,
    read_snapshot: &Arc<Mutex<crate::runtime::storage::transcript::SessionSnapshot>>,
    kind: impl Into<String>,
    data: Value,
) -> Result<crate::runtime::storage::transcript::SessionEntry> {
    append_session_entry_with_trigger(persistence, read_snapshot, kind, data, false)
}

pub(crate) fn append_session_entry_with_trigger(
    persistence: Option<&Persistence>,
    read_snapshot: &Arc<Mutex<crate::runtime::storage::transcript::SessionSnapshot>>,
    kind: impl Into<String>,
    data: Value,
    persist_now: bool,
) -> Result<crate::runtime::storage::transcript::SessionEntry> {
    if let Some(persistence) = persistence {
        return persistence.append(read_snapshot, kind, data, persist_now);
    }

    let mut snapshot = read_snapshot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Ok(push_session_entry(&mut snapshot, kind, data))
}

pub(crate) fn push_session_entry(
    snapshot: &mut crate::runtime::storage::transcript::SessionSnapshot,
    kind: impl Into<String>,
    data: Value,
) -> crate::runtime::storage::transcript::SessionEntry {
    let entry = crate::runtime::storage::transcript::SessionEntry {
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
pub(crate) fn is_projected_message_entry(entry: &SessionEntry) -> bool {
    match entry.kind.as_str() {
        "message" | COMPACTION_ENTRY_KIND => true,
        "custom_message" => entry.data["customType"] == crate::runtime::RUNTIME_NOTIFICATION_TYPE,
        BRANCH_SUMMARY_ENTRY_KIND => BranchSummaryData::from_entry(entry)
            .is_some_and(|summary| !summary.summary.trim().is_empty()),
        _ => false,
    }
}

pub(crate) fn decode_runtime_notification(entry: &SessionEntry) -> Result<model::Message> {
    let text = entry.data["content"]
        .as_str()
        .with_context(|| format!("decode runtime notification entry {}", entry.id))?;
    Ok(model::Message::Notification {
        text: text.to_owned(),
        timestamp: entry.created_at_ms,
        display: entry.data["display"] != false,
    })
}

pub(crate) fn active_message_entry_ids(
    persistence: Option<&Persistence>,
    read_snapshot: &Arc<Mutex<crate::runtime::storage::transcript::SessionSnapshot>>,
) -> Result<Vec<EntryId>> {
    Ok(active_conversation(persistence, read_snapshot)?.0)
}

/// The message entries of the active branch, and the permissions the model was
/// last told about there. The latter is `None` for a branch without a response
/// and for one written before responses recorded them.
pub(crate) fn active_conversation(
    persistence: Option<&Persistence>,
    read_snapshot: &Arc<Mutex<crate::runtime::storage::transcript::SessionSnapshot>>,
) -> Result<(Vec<EntryId>, Option<agent::AnnouncedPermissions>)> {
    if let Some(persistence) = persistence
        && persistence.is_persisted()
    {
        use crate::runtime::storage::transcript::index::read_entries_at_offsets;
        return persistence
            .store
            .with_indexed_session(persistence.id, |index, file, path| {
                let branch = index.active_branch_indices()?;
                let entry_ids = branch
                    .iter()
                    .filter_map(|&idx| {
                        let entry = &index.entries[idx as usize];
                        entry.digest.is_projected_message().then_some(entry.id)
                    })
                    .collect();
                let announced_idx = branch.iter().rev().copied().find(|&idx| {
                    index.entries[idx as usize]
                        .digest
                        .has_announced_permissions()
                });
                let announced = match announced_idx {
                    Some(idx) => read_entries_at_offsets(file, path, index, &[idx])?
                        .pop()
                        .and_then(|entry| entry.data.get(ANNOUNCED_PERMISSIONS_FIELD).cloned())
                        .and_then(|value| agent::AnnouncedPermissions::deserialize(value).ok()),
                    None => None,
                };
                Ok((entry_ids, announced))
            })
            .map_err(Into::into);
    }
    let snapshot = read_snapshot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let branch = snapshot.active_branch()?;
    let announced = branch
        .iter()
        .rev()
        .find_map(|entry| entry.data.get(ANNOUNCED_PERMISSIONS_FIELD))
        .and_then(|value| agent::AnnouncedPermissions::deserialize(value).ok());
    let entry_ids = branch
        .into_iter()
        .filter(|entry| is_projected_message_entry(entry))
        .map(|entry| entry.id)
        .collect();
    Ok((entry_ids, announced))
}

pub(crate) type DecodedPersistedSession = (
    Vec<model::Message>,
    std::collections::HashSet<usize>,
    GoalState,
    TodoState,
    PlanState,
    // Axes recorded by a newer writer; `None` for sessions written before the
    // sandbox mode and approval policy were stored separately.
    Option<crate::runtime::permissions::PermissionAxes>,
    codemode::CodeModeStore,
    SessionDefaults,
);

pub(crate) fn decode_persisted_session(
    snapshot: &crate::runtime::storage::transcript::SessionSnapshot,
) -> Result<DecodedPersistedSession> {
    let mut messages = Vec::new();
    let mut message_entry_ids = Vec::new();
    let mut excluded_entry_ids = std::collections::HashSet::new();
    let mut goal = GoalState::default();
    let mut todos = TodoState::default();
    let mut plan = PlanState::default();
    let mut permission_axes = None;
    let mut codemode_store = codemode::CodeModeStore::default();
    for entry in snapshot.active_branch()? {
        match entry.kind.as_str() {
            "message" => {
                if entry
                    .data
                    .get(RPC_BASH_DATA_FIELD)
                    .and_then(|bash| bash.get("excludeFromContext"))
                    .and_then(Value::as_bool)
                    == Some(true)
                {
                    excluded_entry_ids.insert(entry.id);
                }
                messages.push(serde_json::from_value(entry.data.clone()).with_context(|| {
                    format!("decode persisted conversation entry {}", entry.id)
                })?);
                message_entry_ids.push(entry.id);
            }
            "custom_message"
                if entry.data["customType"] == crate::runtime::RUNTIME_NOTIFICATION_TYPE =>
            {
                messages.push(decode_runtime_notification(entry)?);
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
            "permission_state" => {
                let axes = crate::runtime::permissions::PermissionAxes::deserialize(&entry.data)
                    .with_context(|| {
                        format!("decode persisted permission state entry {}", entry.id)
                    })?;
                plan.permission_changed(axes.for_host().sandbox_mode);
                permission_axes = Some(axes);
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
                        author: None,
                        room_class: None,
                    });
                    message_entry_ids.push(entry.id);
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
        permission_axes,
        codemode_store,
        persisted_session_settings(snapshot)?,
    ))
}

/// Decode a persisted session using its compact byte-offset index without
/// materializing a full [`SessionSnapshot`] JSON DOM.
///
/// Messages strictly before the active compaction checkpoint's retained tail
/// are emitted as compact [`model::Message::Archived`] pointers without even
/// reading their JSON lines from disk; only state entries and post-compaction
/// messages are seek-read and deserialized.
pub(crate) fn decode_persisted_session_indexed(
    store: &SessionStore,
    id: SessionId,
) -> Result<(
    Arc<crate::runtime::storage::transcript::index::IndexedSession>,
    DecodedPersistedSession,
)> {
    use crate::runtime::storage::transcript::index::{
        IndexedEntryDigest, msg_flags, read_entries_at_offsets,
    };

    let mut out: Option<
        Result<(
            Arc<crate::runtime::storage::transcript::index::IndexedSession>,
            DecodedPersistedSession,
        )>,
    > = None;
    let session_file: Arc<Path> = Arc::from(store.session_path(id));

    let index_arc = store.load_index(id)?;
    store.with_indexed_session(id, |index, file, path| {
        let work = (|| -> Result<DecodedPersistedSession> {
            let branch = index.active_branch_indices()?;

            // Map each projected message entry's branch position to its 0-based
            // message index so compaction retained_source_start maps back to a
            // branch position cleanly.
            let mut projected_branch_positions: Vec<usize> = Vec::new();
            let mut last_agent_settings: Option<u32> = None;
            let mut last_goal: Option<u32> = None;
            let mut last_todo: Option<u32> = None;
            let mut last_plan: Option<u32> = None;
            let mut permission_indices: Vec<u32> = Vec::new();
            let mut context_edit_indices: Vec<u32> = Vec::new();
            let mut codemode_indices: Vec<u32> = Vec::new();

            let mut newest_compaction_pos: Option<usize> = None;
            for (pos, &idx) in branch.iter().enumerate() {
                let meta = &index.entries[idx as usize];
                if meta.digest.is_projected_message() {
                    projected_branch_positions.push(pos);
                }
                match meta.digest {
                    IndexedEntryDigest::Compaction { .. } => {
                        newest_compaction_pos = Some(pos);
                    }
                    IndexedEntryDigest::Message(msg)
                        if msg.has(
                            msg_flags::IS_LOCAL_CHECKPOINT | msg_flags::IS_SERVER_CHECKPOINT,
                        ) =>
                    {
                        newest_compaction_pos = Some(pos);
                    }
                    IndexedEntryDigest::ContextEdit => context_edit_indices.push(idx),
                    IndexedEntryDigest::GoalState => last_goal = Some(idx),
                    IndexedEntryDigest::TodoState => last_todo = Some(idx),
                    IndexedEntryDigest::PlanState => {
                        last_plan = Some(idx);
                        // Keep permission updates that follow the latest plan state.
                        let latest_perm = permission_indices.last().copied();
                        permission_indices.clear();
                        if let Some(p_idx) = latest_perm {
                            permission_indices.push(p_idx);
                        }
                    }
                    IndexedEntryDigest::PermissionState => permission_indices.push(idx),
                    IndexedEntryDigest::CodeModeStore => codemode_indices.push(idx),
                    IndexedEntryDigest::AgentSettingsChange => last_agent_settings = Some(idx),
                    _ => {}
                }
            }

            // Compute the earliest branch position whose projected messages must
            // be materialized in RAM (at and after the newest compaction's kept tail).
            let mut keep_from_pos = 0usize;
            if let Some(cp_pos) = newest_compaction_pos {
                let cp_idx = branch[cp_pos];
                match index.entries[cp_idx as usize].digest {
                    IndexedEntryDigest::Compaction {
                        first_kept_entry_id: Some(first_kept_id),
                    } => {
                        keep_from_pos = branch[..cp_pos]
                            .iter()
                            .position(|&idx| index.entries[idx as usize].id == first_kept_id)
                            .unwrap_or(cp_pos);
                    }
                    IndexedEntryDigest::Compaction {
                        first_kept_entry_id: None,
                    } => {
                        keep_from_pos = cp_pos;
                    }
                    IndexedEntryDigest::Message(_) => {
                        // Legacy local or server compaction checkpoint stored as a message entry:
                        // seek just this one entry to read retained_source_start / retained_messages.
                        if let Some(cp_entry) =
                            read_entries_at_offsets(file, path, index, &[cp_idx])?.pop()
                            && let Ok(cp_msg) =
                                serde_json::from_value::<model::Message>(cp_entry.data)
                            && let Some((retained_start, retained_count)) =
                                agent::checkpoint_retained_cutoff(&cp_msg)
                        {
                            if let Some(start_msg_idx) = retained_start {
                                keep_from_pos = projected_branch_positions
                                    .get(start_msg_idx)
                                    .copied()
                                    .unwrap_or(cp_pos);
                            } else if retained_count == 0 {
                                keep_from_pos = cp_pos;
                            } else {
                                // Legacy checkpoint without explicit source start: walk backward
                                // counting `retained_count` non-checkpoint non-excluded messages.
                                let cp_msg_pos = projected_branch_positions
                                    .iter()
                                    .position(|&p| p == cp_pos)
                                    .unwrap_or(0);
                                let mut kept = 0usize;
                                let mut start_pos = cp_pos;
                                for &candidate_pos in
                                    projected_branch_positions[..cp_msg_pos].iter().rev()
                                {
                                    let meta = &index.entries[branch[candidate_pos] as usize];
                                    let skip = match meta.digest {
                                        IndexedEntryDigest::Compaction { .. } => true,
                                        IndexedEntryDigest::Message(m) => m.has(
                                            msg_flags::IS_LOCAL_CHECKPOINT
                                                | msg_flags::IS_SERVER_CHECKPOINT
                                                | msg_flags::EXCLUDE_FROM_CONTEXT
                                                | msg_flags::STOP_REASON_STEERED,
                                        ),
                                        _ => false,
                                    };
                                    if skip {
                                        continue;
                                    }
                                    start_pos = candidate_pos;
                                    kept += 1;
                                    if kept >= retained_count {
                                        break;
                                    }
                                }
                                keep_from_pos = start_pos;
                            }
                        } else {
                            keep_from_pos = cp_pos;
                        }
                    }
                    _ => {}
                }
            }

            // Collect only the entry indices that genuinely need to be read from disk.
            let mut seek_set = std::collections::BTreeSet::<u32>::new();
            for &idx in &context_edit_indices {
                seek_set.insert(idx);
            }
            if let Some(idx) = last_goal {
                seek_set.insert(idx);
            }
            if let Some(idx) = last_todo {
                seek_set.insert(idx);
            }
            if let Some(idx) = last_plan {
                seek_set.insert(idx);
            }
            for &idx in &permission_indices {
                seek_set.insert(idx);
            }
            for &idx in &codemode_indices {
                seek_set.insert(idx);
            }
            if let Some(idx) = last_agent_settings {
                seek_set.insert(idx);
            }
            for &idx in &branch[keep_from_pos..] {
                if index.entries[idx as usize].digest.is_projected_message() {
                    seek_set.insert(idx);
                }
            }

            let seek_indices: Vec<u32> = seek_set.into_iter().collect();
            let loaded_entries = read_entries_at_offsets(file, path, index, &seek_indices)?;
            let mut entry_map: HashMap<u32, SessionEntry> =
                seek_indices.into_iter().zip(loaded_entries).collect();

            let interned_identities: Vec<Arc<(String, String, String)>> = index
                .assistant_identities
                .iter()
                .cloned()
                .map(Arc::new)
                .collect();

            let mut messages = Vec::with_capacity(projected_branch_positions.len());
            let mut message_entry_ids = Vec::with_capacity(projected_branch_positions.len());
            let mut excluded_entry_ids = std::collections::HashSet::new();
            let mut goal = GoalState::default();
            let mut todos = TodoState::default();
            let mut plan = PlanState::default();
            let mut permission_axes = None;
            let mut codemode_store = codemode::CodeModeStore::default();

            for (pos, &idx) in branch.iter().enumerate() {
                let meta = &index.entries[idx as usize];
                if pos < keep_from_pos && meta.digest.is_projected_message() {
                    if let IndexedEntryDigest::Message(msg) = meta.digest
                        && msg.has(msg_flags::EXCLUDE_FROM_CONTEXT)
                    {
                        excluded_entry_ids.insert(meta.id);
                    }
                    messages.push(model::Message::Archived(
                        model::ArchivedMessage::from_indexed(
                            Arc::clone(&session_file),
                            meta,
                            &interned_identities,
                        ),
                    ));
                    message_entry_ids.push(meta.id);
                    continue;
                }

                match meta.digest {
                    IndexedEntryDigest::Message(_) => {
                        let entry = entry_map
                            .remove(&idx)
                            .expect("post-compaction message was seek-read");
                        if entry
                            .data
                            .get(RPC_BASH_DATA_FIELD)
                            .and_then(|bash| bash.get("excludeFromContext"))
                            .and_then(Value::as_bool)
                            == Some(true)
                        {
                            excluded_entry_ids.insert(entry.id);
                        }
                        messages.push(serde_json::from_value(entry.data).with_context(|| {
                            format!("decode persisted conversation entry {}", entry.id)
                        })?);
                        message_entry_ids.push(entry.id);
                    }
                    IndexedEntryDigest::CustomMessage {
                        is_runtime_notification: true,
                        ..
                    } => {
                        let entry = entry_map
                            .remove(&idx)
                            .expect("post-compaction notification was seek-read");
                        messages.push(decode_runtime_notification(&entry)?);
                        message_entry_ids.push(entry.id);
                    }
                    IndexedEntryDigest::Compaction { .. } => {
                        let entry = entry_map
                            .remove(&idx)
                            .expect("post-compaction compaction entry was seek-read");
                        messages.push(agent::compaction_entry_message(&entry.data).with_context(
                            || format!("decode persisted compaction entry {}", entry.id),
                        )?);
                        message_entry_ids.push(entry.id);
                    }
                    IndexedEntryDigest::BranchSummary { non_empty: true } => {
                        let entry = entry_map
                            .remove(&idx)
                            .expect("post-compaction branch summary was seek-read");
                        let summary = BranchSummaryData::from_entry(&entry).with_context(|| {
                            format!("decode persisted branch summary entry {}", entry.id)
                        })?;
                        if !summary.summary.trim().is_empty() {
                            messages.push(model::Message::UserAt {
                                text: agent::branch_summary::branch_summary_context_text(
                                    &summary.summary,
                                ),
                                timestamp: entry.created_at_ms,
                                author: None,
                                room_class: None,
                            });
                            message_entry_ids.push(entry.id);
                        }
                    }
                    IndexedEntryDigest::ContextEdit => {
                        let entry = entry_map.remove(&idx).expect("context_edit was seek-read");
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
                    IndexedEntryDigest::GoalState if Some(idx) == last_goal => {
                        let entry = entry_map.remove(&idx).expect("goal_state was seek-read");
                        goal = serde_json::from_value(entry.data).with_context(|| {
                            format!("decode persisted goal state entry {}", entry.id)
                        })?;
                    }
                    IndexedEntryDigest::TodoState if Some(idx) == last_todo => {
                        let entry = entry_map.remove(&idx).expect("todo_state was seek-read");
                        todos = serde_json::from_value(entry.data).with_context(|| {
                            format!("decode persisted TODO state entry {}", entry.id)
                        })?;
                    }
                    IndexedEntryDigest::PlanState if Some(idx) == last_plan => {
                        let entry = entry_map.remove(&idx).expect("plan_state was seek-read");
                        plan = serde_json::from_value(entry.data).with_context(|| {
                            format!("decode persisted plan state entry {}", entry.id)
                        })?;
                    }
                    IndexedEntryDigest::PermissionState => {
                        if let Some(entry) = entry_map.remove(&idx) {
                            let axes = crate::runtime::permissions::PermissionAxes::deserialize(
                                &entry.data,
                            )
                            .with_context(|| {
                                format!("decode persisted permission state entry {}", entry.id)
                            })?;
                            if last_plan.is_some_and(|p| idx > p) {
                                plan.permission_changed(axes.for_host().sandbox_mode);
                            }
                            permission_axes = Some(axes);
                        }
                    }
                    IndexedEntryDigest::CodeModeStore => {
                        let entry = entry_map
                            .remove(&idx)
                            .expect("codemode_store was seek-read");
                        let writes: codemode::StoreWrites = serde_json::from_value(entry.data)
                            .with_context(|| {
                                format!("decode persisted CodeMode store entry {}", entry.id)
                            })?;
                        codemode::apply_store_writes(&mut codemode_store, &writes);
                    }
                    _ => {}
                }
            }

            goal.mark_persisted();
            let retry_excluded_messages = message_entry_ids
                .iter()
                .enumerate()
                .filter_map(|(i, entry_id)| excluded_entry_ids.contains(entry_id).then_some(i))
                .collect();
            let settings_entry = last_agent_settings.and_then(|idx| entry_map.remove(&idx));
            let settings = crate::runtime::model_selection::decode_session_settings_from_parts(
                &index.metadata.0,
                settings_entry.as_ref(),
            )?;

            messages.shrink_to_fit();
            message_entry_ids.shrink_to_fit();
            Ok((
                messages,
                retry_excluded_messages,
                goal,
                todos,
                plan,
                permission_axes,
                codemode_store,
                settings,
            ))
        })();
        out = Some(work.map(|decoded| (Arc::clone(&index_arc), decoded)));
        Ok(())
    })?;
    out.expect("indexed decode ran")
}

/// Immediately replace persisted pre-compaction messages in `messages` with
/// compact [`model::Message::Archived`] byte-offset pointers after a live
/// automatic or manual compaction completes, keeping continuous long-running
/// sessions bounded in memory.
pub(crate) fn archive_compacted_messages(
    messages: &mut [model::Message],
    persistence: Option<&Persistence>,
    entry_ids: &[EntryId],
) {
    let Some(persistence) = persistence.filter(|p| p.is_persisted()) else {
        return;
    };
    let Some((cp_index, (retained_start, retained_count))) = messages
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, msg)| agent::checkpoint_retained_cutoff(msg).map(|cut| (i, cut)))
    else {
        return;
    };
    let cutoff = match retained_start {
        Some(start) => start.min(cp_index),
        None if retained_count == 0 => cp_index,
        None => return,
    };
    if cutoff == 0
        || messages[..cutoff]
            .iter()
            .all(|msg| matches!(msg, model::Message::Archived(_)))
    {
        return;
    }
    let Ok(index) = persistence.store.load_index(persistence.id) else {
        return;
    };
    let session_file: Arc<Path> = Arc::from(persistence.store.session_path(persistence.id));
    let interned_identities: Vec<Arc<(String, String, String)>> = index
        .assistant_identities
        .iter()
        .cloned()
        .map(Arc::new)
        .collect();
    for (i, message) in messages.iter_mut().enumerate().take(cutoff) {
        if matches!(message, model::Message::Archived(_)) {
            continue;
        }
        let Some(&entry_id) = entry_ids.get(i) else {
            continue;
        };
        let Some(&entry_idx) = index.by_id.get(&entry_id) else {
            continue;
        };
        let meta = &index.entries[entry_idx as usize];
        *message = model::Message::Archived(model::ArchivedMessage::from_indexed(
            Arc::clone(&session_file),
            meta,
            &interned_identities,
        ));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_persisted_session_aligns_message_entry_ids_across_branch_summary() -> Result<()> {
        let mut snapshot = crate::runtime::storage::transcript::SessionSnapshot {
            id: crate::runtime::storage::transcript::SessionId::new(),
            created_at_ms: 1,
            metadata: crate::runtime::storage::transcript::SessionMetadata::empty(),
            entries: Vec::new(),
            active_leaf: None,
        };
        let first = push_session_entry(
            &mut snapshot,
            "message",
            serde_json::to_value(model::Message::User("first".to_owned()))?,
        );
        let summary = push_session_entry(
            &mut snapshot,
            BRANCH_SUMMARY_ENTRY_KIND,
            serde_json::json!({
                "fromId": first.id.to_string(),
                "summary": "abandoned work summary",
            }),
        );
        let failed = push_session_entry(
            &mut snapshot,
            "message",
            serde_json::to_value(model::Message::Assistant {
                text: "failed".to_owned(),
                tool_calls: Vec::new(),
                usage: None,
                stop_reason: Some("error".to_owned()),
                response_id: None,
                replay: None,
            })?,
        );
        push_session_entry(
            &mut snapshot,
            "context_edit",
            serde_json::json!({
                "excludeEntryIds": [failed.id.to_string()],
                "reason": "auto_retry",
            }),
        );

        let (messages, excluded, ..) = decode_persisted_session(&snapshot)?;
        assert_eq!(messages.len(), 3);
        assert_eq!(excluded, std::collections::HashSet::from([2]));
        let entry_ids = active_message_entry_ids(None, &Arc::new(Mutex::new(snapshot)))?;
        assert_eq!(entry_ids, vec![first.id, summary.id, failed.id]);
        Ok(())
    }
}
