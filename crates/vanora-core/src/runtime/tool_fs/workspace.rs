//! Session filesystem scope, editor buffers, and per-path mutation locks.

use std::{
    collections::HashMap,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
};

use anyhow::{Context, Result, bail};
use tokio::io::AsyncReadExt;

use crate::runtime::{CancellationToken, lsp::WorkspaceLsp, skills::SkillCatalog};

use super::{
    EditorBuffers, LocalToolFileSystem, ToolFileSystem, ToolPath,
    paths::{ensure_inside_task, starts_with_native},
    read_state::{self, EditReadStatus, ReadFileState},
};

const MAX_EDITOR_TEXT_BYTES: usize = 8 * 1024 * 1024;

/// Judges the file to which a requested path led. It takes the path as the call
/// spells it, then the file as [`ToolFileSystem::display_path`] spells it.
pub(crate) type TargetRules = Arc<dyn Fn(&str, &str) -> Result<()> + Send + Sync>;

/// Filesystem scope shared by a session's built-in file tools.
#[derive(Clone)]
pub struct ToolWorkspace {
    pub(crate) file_system: Arc<dyn ToolFileSystem>,
    pub(crate) root: ToolPath,
    pub(crate) workspace_trusted: bool,
    /// Readable skill resources are supported by the native local backend.
    skills: Option<Arc<SkillCatalog>>,
    /// Per-path locks shared by cloned/scoped handles, used to serialize
    /// built-in reads and writes without blocking operations on other files.
    path_locks: Arc<Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>>,
    /// Language servers are only available to local workspaces.
    lsp: Option<Arc<WorkspaceLsp>>,
    editor_buffers: Option<Arc<dyn EditorBuffers>>,
    additional_roots: Arc<[PathBuf]>,
    /// Only set in the handle of one running call.
    target_rules: Option<TargetRules>,
    /// Content-digest tracking for read-before-edit/write/delete preconditions.
    /// Shared across cloned handles unless replaced with `with_fresh_read_state`.
    read_state: Option<Arc<ReadFileState>>,
}

impl ToolWorkspace {
    /// Construct a workspace backed by a custom local or remote filesystem.
    pub fn new(root: ToolPath, file_system: Arc<dyn ToolFileSystem>) -> Self {
        Self {
            file_system,
            root,
            workspace_trusted: false,
            skills: None,
            path_locks: Arc::new(Mutex::new(HashMap::new())),
            lsp: None,
            editor_buffers: None,
            additional_roots: Arc::default(),
            target_rules: None,
            read_state: None,
        }
    }

    /// Construct the default local filesystem workspace.
    pub fn local(root: impl AsRef<Path>) -> Result<Self> {
        Self::local_with_trust(root, true)
    }

    pub(crate) fn local_with_trust(
        root: impl AsRef<Path>,
        workspace_trusted: bool,
    ) -> Result<Self> {
        Self::local_internal(root, workspace_trusted, None, None)
    }

    pub(crate) fn local_for_session(
        root: impl AsRef<Path>,
        workspace_trusted: bool,
        host_task_checkout: Option<&Path>,
    ) -> Result<Self> {
        Self::local_internal(
            root,
            workspace_trusted,
            host_task_checkout,
            Some(Arc::new(ReadFileState::new(false))),
        )
    }

    fn local_internal(
        root: impl AsRef<Path>,
        workspace_trusted: bool,
        host_task_checkout: Option<&Path>,
        read_state: Option<Arc<ReadFileState>>,
    ) -> Result<Self> {
        let root = root
            .as_ref()
            .canonicalize()
            .with_context(|| format!("resolve tool directory {}", root.as_ref().display()))?;
        if !root.is_dir() {
            bail!("tool directory {} is not a directory", root.display());
        }
        if let Some(checkout) = host_task_checkout {
            ensure_inside_task(&root, checkout)?;
        }
        // Even a user-configured language server can run workspace build scripts.
        let lsp = workspace_trusted.then(|| Arc::new(WorkspaceLsp::new(&root)));
        let file_system = LocalToolFileSystem::for_workspace(&root, host_task_checkout)?;
        Ok(Self {
            workspace_trusted,
            skills: Some(Arc::default()),
            lsp,
            read_state,
            ..Self::new(
                ToolPath::new(root.to_string_lossy().into_owned()),
                Arc::new(file_system),
            )
        })
    }

    pub(crate) fn set_file_access(&self, read_outside: bool, write_outside: bool) {
        self.file_system
            .set_file_access(read_outside, write_outside);
    }

    pub(crate) fn set_privacy_filter(&self, enabled: bool) {
        self.file_system.set_privacy_filter(enabled);
    }

    pub(crate) fn local_root(&self) -> Option<PathBuf> {
        self.file_system.local_path(&self.root)
    }

    pub(crate) fn action_review_root(&self) -> Option<PathBuf> {
        // A native file snapshot cannot stand in for an editor buffer or remote file.
        if self.workspace_trusted && self.editor_buffers.is_none() {
            self.local_root()
        } else {
            None
        }
    }

    pub(crate) fn local_for_workflow_step(&self, root: &Path, trusted: bool) -> Result<Self> {
        // Share mutation locks and read state with the session, but keep access settings per step.
        let mut workspace = Self::local_with_trust(root, trusted && self.workspace_trusted)?;
        workspace.path_locks = Arc::clone(&self.path_locks);
        workspace.read_state = self.read_state.clone();
        if trusted && self.workspace_trusted {
            workspace.lsp = self.lsp.clone();
        }
        Ok(workspace)
    }

    pub(crate) fn with_read_tracking(mut self) -> Self {
        if self.read_state.is_none() {
            self.read_state = Some(Arc::new(ReadFileState::new(false)));
        }
        self
    }

    pub(crate) fn with_fresh_read_state(&self, needs_history_seed: bool) -> Self {
        let mut workspace = self.clone();
        workspace.read_state = self
            .read_state
            .is_some()
            .then(|| Arc::new(ReadFileState::new(needs_history_seed)));
        workspace
    }

    pub(crate) fn has_read_tracking(&self) -> bool {
        self.read_state.is_some()
    }

    pub(crate) fn reset_read_state(&self, needs_history_seed: bool) {
        if let Some(read_state) = &self.read_state {
            read_state.reset(needs_history_seed);
        }
    }

    pub(crate) async fn ensure_read_state_seeded(
        &self,
        messages: &[crate::runtime::model::Message],
    ) {
        read_state::ensure_read_state_seeded(self, messages).await;
    }

    pub(super) fn read_state(&self) -> Option<&ReadFileState> {
        self.read_state.as_deref()
    }

    pub(crate) fn record_read_range(
        &self,
        path: &ToolPath,
        sha256: [u8; 32],
        start_line: usize,
        end_line: usize,
        total_lines: usize,
        complete_file: bool,
    ) {
        if let Some(read_state) = &self.read_state {
            read_state.record_read_range(
                path,
                sha256,
                start_line,
                end_line,
                total_lines,
                complete_file,
            );
        }
    }

    pub(crate) fn record_full_read(&self, path: &ToolPath, sha256: [u8; 32]) {
        if let Some(read_state) = &self.read_state {
            read_state.record_full_read(path, sha256);
        }
    }

    pub(crate) fn record_file_written(&self, path: &ToolPath, bytes: &[u8]) {
        if let Some(read_state) = &self.read_state {
            read_state.record_file_written(path, bytes);
        }
    }

    pub(crate) fn record_file_written_if_tracked(&self, path: &ToolPath, bytes: &[u8]) {
        if let Some(read_state) = &self.read_state {
            read_state.record_file_written_if_tracked(path, bytes);
        }
    }

    pub(crate) fn record_file_deleted(&self, path: &ToolPath) {
        if let Some(read_state) = &self.read_state {
            read_state.record_file_deleted(path);
        }
    }

    pub(crate) fn check_targeted_edit(
        &self,
        path: &ToolPath,
        current_disk_sha256: [u8; 32],
    ) -> Result<EditReadStatus> {
        match &self.read_state {
            Some(read_state) => read_state.check_targeted_edit(path, current_disk_sha256),
            None => Ok(EditReadStatus::Untracked),
        }
    }

    pub(crate) fn check_full_overwrite(
        &self,
        path: &ToolPath,
        current_disk_sha256: [u8; 32],
    ) -> Result<()> {
        match &self.read_state {
            Some(read_state) => read_state.check_full_overwrite(path, current_disk_sha256),
            None => Ok(()),
        }
    }

    pub(crate) fn check_delete_read(
        &self,
        path: &ToolPath,
        current_disk_sha256: [u8; 32],
    ) -> Result<()> {
        match &self.read_state {
            Some(read_state) => read_state.check_delete_read(path, current_disk_sha256),
            None => Ok(()),
        }
    }

    /// A handle to this workspace for a child that works in the same folder
    /// with fewer rights.
    ///
    /// The filesystem holds the access settings, so a shared one would apply
    /// the child's settings to its parent as well. Mutation locks, language
    /// servers, skills, and editor buffers stay shared.
    pub(crate) fn with_own_access(&self) -> Self {
        let mut workspace = self.clone();
        if let Some(file_system) = self.file_system.with_own_access() {
            workspace.file_system = file_system;
        }
        workspace
    }

    pub(crate) fn set_target_rules(&mut self, rules: TargetRules) {
        self.target_rules = Some(rules);
    }

    /// Refuse a file that the rules of the running call withhold, although they
    /// let it use `requested`, the path that led there.
    pub(crate) fn check_target(&self, requested: &str, target: &ToolPath) -> Result<()> {
        match &self.target_rules {
            Some(rules) => rules(
                requested,
                &self.file_system.display_path(&self.root, target),
            ),
            None => Ok(()),
        }
    }

    pub(crate) fn has_local_skill_reader(&self) -> bool {
        self.skills.is_some()
    }

    pub(crate) fn lsp(&self) -> Option<&Arc<WorkspaceLsp>> {
        self.lsp.as_ref()
    }

    pub(crate) fn disable_lsp(&mut self) {
        self.lsp = None;
    }

    pub(crate) fn set_skill_catalog(&mut self, skills: Arc<SkillCatalog>) {
        if let Some(catalog) = &mut self.skills {
            *catalog = skills;
        }
    }

    /// Whether a frontend consumes whole-file before/after text for its diff.
    ///
    /// An in-place editor is the signal: the tools that report such a diff only
    /// do so when one is attached, which keeps file contents out of a transcript
    /// that no frontend will render.
    pub(crate) fn has_editor_buffers(&self) -> bool {
        self.editor_buffers.is_some()
    }

    pub(crate) fn set_editor_buffers(&mut self, editor: Arc<dyn EditorBuffers>) {
        self.editor_buffers = Some(editor);
    }

    pub(crate) fn set_additional_roots(&mut self, roots: Arc<[PathBuf]>) -> Result<()> {
        self.file_system.set_additional_roots(Arc::clone(&roots))?;
        self.additional_roots = roots;
        Ok(())
    }

    async fn read_editor_text(
        &self,
        path: &ToolPath,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>> {
        let Some(editor) = &self.editor_buffers else {
            return Ok(None);
        };
        let Some(native) = self.file_system.local_path(path) else {
            return Ok(None);
        };
        if !self
            .local_root()
            .is_some_and(|root| starts_with_native(&native, &root))
            && !self
                .additional_roots
                .iter()
                .any(|root| starts_with_native(&native, root))
        {
            return Ok(None);
        }
        let text = tokio::select! {
            biased;
            _ = cancellation.cancelled() => bail!("Operation aborted"),
            text = editor.read_text(&native) => text?,
        };
        anyhow::ensure!(
            text.as_ref()
                .is_none_or(|text| text.len() <= MAX_EDITOR_TEXT_BYTES),
            "editor buffer exceeds the supported size for {}",
            path.as_str()
        );
        Ok(text)
    }

    pub(crate) async fn editor_file_snapshot(
        &self,
        path: &ToolPath,
        disk_size: Option<u64>,
        prefix: &[u8],
        cancellation: &CancellationToken,
    ) -> Result<Option<Arc<[u8]>>> {
        if disk_size.is_some_and(|bytes| bytes > MAX_EDITOR_TEXT_BYTES as u64)
            || prefix.contains(&0)
            || std::str::from_utf8(prefix).is_err_and(|error| error.error_len().is_some())
        {
            return Ok(None);
        }
        let text = self.read_editor_text(path, cancellation).await?;
        Ok(text.map(|text| Arc::from(text.into_bytes())))
    }

    /// Validate an editor text snapshot against the guarded disk version.
    /// The result keeps the previous text for a frontend's completed diff.
    pub(crate) async fn editor_write_base(
        &self,
        path: &ToolPath,
        expected: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<Option<Option<String>>> {
        if self.editor_buffers.is_none() {
            return Ok(None);
        }
        let mut disk = match self.file_system.open_read(path).await {
            Ok(file) => Some(file.reader.take(MAX_EDITOR_TEXT_BYTES as u64 + 1)),
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == ErrorKind::NotFound) =>
            {
                None
            }
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        if let Some(reader) = &mut disk {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => bail!("Operation aborted"),
                result = reader.read_to_end(&mut bytes) => { result?; }
            }
        }
        anyhow::ensure!(
            bytes.len() <= MAX_EDITOR_TEXT_BYTES,
            "file exceeds the size for checking unsaved editor changes: {}",
            path.as_str()
        );
        let previous = disk
            .is_some()
            .then(|| String::from_utf8(bytes))
            .transpose()
            .with_context(|| format!("check the text file {}", path.as_str()))?;
        if expected.is_some_and(|expected| previous.as_deref() != Some(expected)) {
            bail!(
                "{} changed on disk before the edit was applied; retry the edit.",
                path.as_str()
            );
        }
        let editor = self.read_editor_text(path, cancellation).await?;
        if let Some(editor) = editor
            && previous
                .as_deref()
                .is_none_or(|text| !equivalent_editor_text(text, &editor))
        {
            bail!(
                "{} has editor changes that differ from disk. Save the file or resolve the conflict before retrying.",
                path.as_str()
            );
        }
        Ok(Some(previous))
    }

    /// Resolve a path supplied to the built-in read tool.
    pub(crate) async fn resolve_for_read(&self, input: &str) -> Result<ToolPath> {
        let workspace_result = self.file_system.resolve_existing(&self.root, input).await;
        let requested_path = Path::new(input);
        if workspace_result.is_ok() || !requested_path.is_absolute() {
            return workspace_result;
        }
        let Some(skills) = &self.skills else {
            return workspace_result;
        };
        let Some(skill_root) = skills.read_root(requested_path) else {
            return workspace_result;
        };
        let root = ToolPath::new(skill_root.to_string_lossy().into_owned());
        let path = self.file_system.resolve_existing(&root, input).await?;
        // The parent of a standalone skill provides only a containment check.
        // The canonical destination must still be a selected skill resource.
        if skills.read_root(Path::new(path.as_str())).is_none() {
            bail!("path escapes the configured skill: {input}");
        }
        Ok(path)
    }

    /// Acquire the shared per-path lock used by built-in readers and writers.
    pub(crate) async fn lock_path(&self, path: &ToolPath) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self
                .path_locks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            locks.retain(|_, lock| lock.strong_count() > 0);
            locks
                .get(path.as_str())
                .and_then(Weak::upgrade)
                .unwrap_or_else(|| {
                    let lock = Arc::new(tokio::sync::Mutex::new(()));
                    locks.insert(path.as_str().to_owned(), Arc::downgrade(&lock));
                    lock
                })
        };
        lock.lock_owned().await
    }

    /// Acquire several paths at once for one multi-file mutation.
    ///
    /// Locks are taken in a stable path order because two callers that hold one
    /// lock each and then wait for the other's would deadlock. Duplicates are
    /// dropped, so a patch that names a path twice takes one lock for it.
    pub(crate) async fn lock_paths(
        &self,
        paths: &[ToolPath],
    ) -> Vec<tokio::sync::OwnedMutexGuard<()>> {
        let mut ordered = paths.iter().collect::<Vec<_>>();
        ordered.sort_by(|left, right| left.as_str().cmp(right.as_str()));
        ordered.dedup_by(|left, right| left.as_str() == right.as_str());
        let mut guards = Vec::with_capacity(ordered.len());
        for path in ordered {
            guards.push(self.lock_path(path).await);
        }
        guards
    }
}

fn equivalent_editor_text(disk: &str, editor: &str) -> bool {
    fn normalized(text: &str) -> String {
        text.trim_start_matches('\u{feff}').replace("\r\n", "\n")
    }
    disk == editor || normalized(disk) == normalized(editor)
}
