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
    pub(crate) fn appended_snapshot(
        &self,
        read_snapshot: &Arc<Mutex<crate::runtime::storage::transcript::SessionSnapshot>>,
    ) -> Option<crate::runtime::storage::transcript::SessionSnapshot> {
        let appended = self
            .appended
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .copied()?;
        let metadata = std::fs::metadata(self.store.session_path(self.id)).ok()?;
        #[cfg(unix)]
        let same_inode = {
            use std::os::unix::fs::MetadataExt as _;
            metadata.dev() == appended.dev && metadata.ino() == appended.ino
        };
        #[cfg(not(unix))]
        let same_inode = true;
        if !same_inode
            || metadata.len() != appended.len
            || metadata.modified().ok() != appended.modified
        {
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

    pub(crate) fn remember_appended(
        &self,
        read_snapshot: &Arc<Mutex<crate::runtime::storage::transcript::SessionSnapshot>>,
    ) {
        let snapshot = read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.remember_appended_locked(&snapshot);
    }

    fn remember_appended_locked(
        &self,
        snapshot: &crate::runtime::storage::transcript::SessionSnapshot,
    ) {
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
            entry_count: snapshot.entries.len(),
            active_leaf: snapshot.active_leaf,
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
                    self.persisted.store(true, Ordering::Release);
                    drop(snapshot);
                    self.remember_appended(read_snapshot);
                }
                return Ok(entry);
            }
        }

        // The in-memory copy stays locked across the write, so two appends of
        // this runtime (a turn and a background subagent's usage record, say)
        // reach the file and the copy in the same order.
        let mut local = read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let AppendedSessionEntry { entry, index } =
            self.store.append_with_index(self.id, kind, data)?;
        // The store just wrote at `index`, so a copy with exactly that many
        // entries only needs the appended entry instead of a full reload.
        if local.entries.len() == index {
            local.entries.push(entry.clone());
            local.active_leaf = Some(entry.id);
            self.remember_appended_locked(&local);
        } else {
            *local = self.store.load(self.id)?;
            *self
                .appended
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
        Ok(entry)
    }

    /// Append a bookkeeping record, such as a background subagent's token
    /// usage, to the saved session this handle names, from outside the turn
    /// that owns the session.
    ///
    /// The in-memory copy takes the entry too while it still describes this
    /// session exactly, so the session never mistakes its own record for a
    /// change made by another runtime. A copy that moved on (to a fork, or
    /// after another writer's change) is left for the next reload.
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
        if local.entries.len() == index {
            local.entries.push(entry.clone());
            local.active_leaf = Some(entry.id);
            self.remember_appended_locked(&local);
        }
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
    let snapshot = read_snapshot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !persisted.load(Ordering::Acquire) {
        store.create_snapshot(&snapshot)?;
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
    if explicit_override {
        return;
    }
    match session_working_directory(snapshot) {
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
    let read = |snapshot: &SessionSnapshot| -> Result<_> {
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
    };
    if let Some(persistence) = persistence {
        read(&persistence.snapshot(read_snapshot)?)
    } else {
        read(
            &read_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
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
