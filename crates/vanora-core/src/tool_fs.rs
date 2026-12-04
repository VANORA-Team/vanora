//! Filesystem execution boundary used by the built-in file tools.
//!
//! Tool handlers own Pi's arguments, permissions, and output formatting. A
//! ToolFileSystem owns path resolution and file access, so a headless host can
//! provide an executor-backed filesystem without changing those tool contracts.

use std::{
    collections::HashMap,
    future::Future,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, Result, bail};
use futures_util::{StreamExt, stream, stream::BoxStream};
use tokio::{
    fs,
    io::{AsyncRead, AsyncReadExt},
};

use crate::{CancellationToken, lsp::WorkspaceLsp, skills::SkillCatalog};

#[cfg(target_os = "linux")]
mod linux_task_files;

/// Boxed future used to keep ToolFileSystem object-safe.
pub type ToolFileSystemFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// Read a frontend's current text buffer for a path resolved by the core.
pub trait EditorBuffers: Send + Sync {
    /// Return `None` when there is no frontend buffer to consult.
    fn read_text<'a>(&'a self, path: &'a Path) -> ToolFileSystemFuture<'a, Option<String>>;
}

const MAX_EDITOR_TEXT_BYTES: usize = 8 * 1024 * 1024;

/// Walk entries sent from the local walker to its stream in one handoff.
const WALK_STREAM_BATCH_ENTRIES: usize = 256;

/// Incremental recursive search events. `Finished` is sent after all entries
/// have been visited and reports whether the configured walk cap was exceeded.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ToolWalkStreamEvent {
    Entry(ToolWalkEntry),
    Finished { truncated: bool },
}

/// Boxed stream used to consume recursive search entries incrementally.
pub type ToolWalkStream<'a> = BoxStream<'a, Result<ToolWalkStreamEvent>>;

/// A path understood by the selected tool filesystem.
///
/// Local implementations use an absolute native path. Other implementations
/// may use an executor URI or another opaque identifier. A backend should use
/// a stable representation for the same resource so built-in file operations
/// can be serialized by the core.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ToolPath(String);

impl ToolPath {
    /// Construct an opaque path for a custom filesystem implementation.
    pub fn new(path: impl Into<String>) -> Self {
        Self(path.into())
    }

    /// Return the path's serialized representation.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// An opened file and its size snapshot, when the backend can provide one.
pub struct ToolReadFile {
    /// Async byte reader. Implementations should bound internal buffering.
    pub reader: Box<dyn AsyncRead + Send + Unpin>,
    /// Initial size for regular files; None means read until EOF.
    pub size_at_open: Option<u64>,
}

/// A direct child returned by a directory listing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolDirectoryEntry {
    pub name: String,
    pub is_directory: bool,
}

/// An entry discovered while walking a workspace for `find` or `grep`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolWalkEntry {
    pub path: ToolPath,
    /// Path from the walk root, with `/` separators.
    pub relative_path: String,
    pub is_directory: bool,
    /// The entry itself is a symbolic link. Searches may list it but must not
    /// follow it, because the target can be outside the workspace.
    pub is_symlink: bool,
}

/// A bounded set of descendants returned by a workspace walk.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ToolWalkResult {
    pub entries: Vec<ToolWalkEntry>,
    pub truncated: bool,
}

/// What a workspace search visitor wants to do with a discovered entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolWalkAction {
    Skip,
    Include,
    Stop,
}

/// Entries accepted by a workspace search visitor.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ToolWalkVisitResult {
    pub entries: Vec<ToolWalkEntry>,
    /// The filesystem walk reached its configured entry cap.
    pub truncated: bool,
    /// The visitor requested an early stop.
    pub visitor_stopped: bool,
}

/// Filesystem operations required by Vanora's built-in file and search tools.
///
/// The root is the configured tool workspace. Implementations must keep all
/// resolved paths inside that workspace and enforce symlink policy themselves.
pub trait ToolFileSystem: Send + Sync {
    /// Install extra workspace roots into a native filesystem backend.
    fn set_additional_roots(&self, roots: Arc<[PathBuf]>) -> Result<()> {
        anyhow::ensure!(roots.is_empty(), "this filesystem has one workspace root");
        Ok(())
    }

    /// Return the native local path represented by `path`, when this backend
    /// can safely provide an isolated Git worktree for subagents.
    ///
    /// Custom filesystems return `None` by default so subagents fail closed
    /// instead of silently sharing a writable remote workspace.
    fn local_path(&self, _path: &ToolPath) -> Option<PathBuf> {
        None
    }

    /// Derive a child workspace after the agent runtime has resolved and
    /// authorized a subagent working directory.
    ///
    /// Backends that use opaque executor paths should override this to map the
    /// local working-directory selection into their own path namespace.
    fn scope_to<'a>(
        &'a self,
        _root: &'a ToolPath,
        local_root: &'a Path,
    ) -> ToolFileSystemFuture<'a, ToolPath> {
        Box::pin(async move { Ok(ToolPath::new(local_root.to_string_lossy().into_owned())) })
    }

    /// Set whether the backend may resolve paths outside its workspace root.
    /// Full access enables both; other sandbox modes leave them false.
    fn set_file_access(&self, _read_outside: bool, _write_outside: bool) {}

    /// Enable or disable multi-user privacy filtering for host secrets and
    /// credential files.
    fn set_privacy_filter(&self, _enabled: bool) {}

    /// Resolve an existing user path and enforce workspace containment.
    fn resolve_existing<'a>(
        &'a self,
        root: &'a ToolPath,
        input: &'a str,
    ) -> ToolFileSystemFuture<'a, ToolPath>;

    /// Resolve a write destination without changing the filesystem. The result
    /// must use a stable canonical key even when parent directories are absent.
    fn resolve_for_write<'a>(
        &'a self,
        root: &'a ToolPath,
        input: &'a str,
    ) -> ToolFileSystemFuture<'a, ToolPath>;

    /// Prepare a resolved destination for writing. The caller holds the
    /// destination's per-path mutation lock for this operation. Backends that
    /// create parent directories or need a final containment check should do
    /// so here rather than during path resolution.
    fn prepare_write<'a>(
        &'a self,
        root: &'a ToolPath,
        path: &'a ToolPath,
    ) -> ToolFileSystemFuture<'a, ()> {
        Box::pin(async move {
            let _ = (root, path);
            Ok(())
        })
    }

    /// Recheck a resolved write destination without creating directories.
    ///
    /// In-place edits call this under the destination's per-path lock so a
    /// symlink or directory swapped in after path resolution cannot redirect
    /// the write outside the workspace or recreate a vanished parent. Backends
    /// that cannot recheck keep the default no-op.
    fn verify_write<'a>(
        &'a self,
        root: &'a ToolPath,
        path: &'a ToolPath,
    ) -> ToolFileSystemFuture<'a, ()> {
        Box::pin(async move {
            let _ = (root, path);
            Ok(())
        })
    }

    /// Open a file as a bounded stream.
    fn open_read<'a>(&'a self, path: &'a ToolPath) -> ToolFileSystemFuture<'a, ToolReadFile>;

    /// Whether a resolved path is a directory.
    ///
    /// Backends that support Vanora's search and listing tools should
    /// implement this metadata operation.
    fn is_directory<'a>(&'a self, path: &'a ToolPath) -> ToolFileSystemFuture<'a, bool> {
        Box::pin(async move {
            let _ = path;
            bail!("this tool filesystem does not support path metadata")
        })
    }

    /// List at most `max_entries` direct children of a resolved directory.
    /// Implementations must bound both returned entries and filesystem work,
    /// observe cancellation during traversal, and return `truncated = true`
    /// when additional children exist. One lookahead entry may be read solely
    /// to determine whether the result was truncated. Implementations may skip
    /// children whose metadata cannot be read, matching Pi's `ls` tool.
    fn read_directory<'a>(
        &'a self,
        path: &'a ToolPath,
        max_entries: usize,
        cancellation: &'a CancellationToken,
    ) -> ToolFileSystemFuture<'a, (Vec<ToolDirectoryEntry>, bool)> {
        Box::pin(async move {
            let _ = path;
            let _ = max_entries;
            let _ = cancellation;
            bail!("this tool filesystem does not support directory listing")
        })
    }

    /// List at most `max_entries` direct child names without reading metadata.
    ///
    /// `ls` sorts the whole directory before deciding which entries to show, so
    /// metadata is only needed for the displayed prefix. Backends should avoid
    /// stat calls here; the default implementation falls back to
    /// [`ToolFileSystem::read_directory`].
    fn read_directory_names<'a>(
        &'a self,
        path: &'a ToolPath,
        max_entries: usize,
        cancellation: &'a CancellationToken,
    ) -> ToolFileSystemFuture<'a, (Vec<String>, bool)> {
        Box::pin(async move {
            let (entries, truncated) = self.read_directory(path, max_entries, cancellation).await?;
            Ok((
                entries.into_iter().map(|entry| entry.name).collect(),
                truncated,
            ))
        })
    }

    /// Build a child path for a direct entry name returned by
    /// [`ToolFileSystem::read_directory_names`].
    fn join_path(&self, directory: &ToolPath, name: &str) -> ToolPath {
        let base = directory.as_str();
        let separator = if base.ends_with('/') { "" } else { "/" };
        ToolPath::new(format!("{base}{separator}{name}"))
    }

    /// Walk visible and hidden entries below a resolved directory, applying
    /// the backend's ignore-file policy and returning at most `max_entries`.
    /// Set `truncated` when additional eligible entries were not returned.
    /// `max_entries` bounds visited entries, including symlinks and special
    /// files that are filtered out, so a search cannot spend unbounded time on
    /// entries it will never return. Do not follow symlinks outside the
    /// workspace.
    fn walk_entries<'a>(
        &'a self,
        root: &'a ToolPath,
        max_entries: usize,
    ) -> ToolFileSystemFuture<'a, ToolWalkResult> {
        Box::pin(async move {
            let _ = root;
            let _ = max_entries;
            bail!("this tool filesystem does not support workspace search")
        })
    }

    /// Walk entries and retain only those accepted by `visitor`. Backends may
    /// stop traversing as soon as the visitor returns `Stop`; the default
    /// implementation filters the bounded result of `walk_entries`.
    fn walk_entries_until<'a>(
        &'a self,
        root: &'a ToolPath,
        max_entries: usize,
        mut visitor: Box<dyn FnMut(&ToolWalkEntry) -> ToolWalkAction + Send + 'static>,
    ) -> ToolFileSystemFuture<'a, ToolWalkVisitResult> {
        Box::pin(async move {
            let walk = self.walk_entries(root, max_entries).await?;
            let mut result = ToolWalkVisitResult {
                truncated: walk.truncated,
                ..ToolWalkVisitResult::default()
            };
            for entry in walk.entries {
                match visitor(&entry) {
                    ToolWalkAction::Skip => {}
                    ToolWalkAction::Include => result.entries.push(entry),
                    ToolWalkAction::Stop => {
                        result.visitor_stopped = true;
                        break;
                    }
                }
            }
            Ok(result)
        })
    }

    /// Stream recursive search entries so consumers can stop filesystem work
    /// as soon as their own result limit is reached. The default backend
    /// buffers its bounded walk; local filesystems override this method.
    fn walk_entries_stream<'a>(
        &'a self,
        root: &'a ToolPath,
        max_entries: usize,
        cancellation: &'a CancellationToken,
    ) -> ToolWalkStream<'a> {
        let events = async move {
            if cancellation.is_cancelled() {
                return vec![Err(anyhow::anyhow!("Operation aborted"))];
            }
            let walk = self.walk_entries(root, max_entries).await;
            if cancellation.is_cancelled() {
                return vec![Err(anyhow::anyhow!("Operation aborted"))];
            }
            match walk {
                Ok(walk) => {
                    let mut events = walk
                        .entries
                        .into_iter()
                        .map(|entry| Ok(ToolWalkStreamEvent::Entry(entry)))
                        .collect::<Vec<_>>();
                    events.push(Ok(ToolWalkStreamEvent::Finished {
                        truncated: walk.truncated,
                    }));
                    events
                }
                Err(error) => vec![Err(error)],
            }
        };
        Box::pin(stream::once(events).flat_map(stream::iter))
    }

    /// Read an existing text file for exact-match editing. Invalid UTF-8 is
    /// replaced with U+FFFD like Pi's buffer decoding, so editing such a file
    /// rewrites the invalid bytes.
    fn read_text<'a>(&'a self, path: &'a ToolPath) -> ToolFileSystemFuture<'a, String>;

    /// Replace a file's contents.
    fn write<'a>(&'a self, path: &'a ToolPath, contents: Vec<u8>) -> ToolFileSystemFuture<'a, ()>;

    /// Publish a new file of private bytes without replacing any existing entry.
    fn create_private<'a>(
        &'a self,
        _root: &'a ToolPath,
        _path: &'a ToolPath,
        _contents: Vec<u8>,
        _cancellation: &'a [&'a CancellationToken],
    ) -> ToolFileSystemFuture<'a, ()> {
        Box::pin(async { bail!("this workspace does not support creating private artifacts") })
    }

    /// Format a resolved path for a tool result.
    fn display_path(&self, root: &ToolPath, path: &ToolPath) -> String;
}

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
        Self::local_for_session(root, workspace_trusted, None)
    }

    pub(crate) fn local_for_session(
        root: impl AsRef<Path>,
        workspace_trusted: bool,
        host_task_checkout: Option<&Path>,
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
        Ok(Self {
            workspace_trusted,
            skills: Some(Arc::default()),
            lsp,
            ..Self::new(
                ToolPath::new(root.to_string_lossy().into_owned()),
                Arc::new(LocalToolFileSystem {
                    #[cfg(unix)]
                    workspace_root: Some(root.clone()),
                    host_task_checkout: host_task_checkout.map(Path::to_path_buf),
                    #[cfg(target_os = "linux")]
                    linux_task_files: host_task_checkout
                        .map(linux_task_files::TaskFiles::open)
                        .transpose()?
                        .map(Arc::new),
                    ..Default::default()
                }),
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
        // Share mutation locks with the session, but keep access settings per step.
        let mut workspace = Self::local_with_trust(root, trusted && self.workspace_trusted)?;
        workspace.path_locks = Arc::clone(&self.path_locks);
        Ok(workspace)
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
}

fn equivalent_editor_text(disk: &str, editor: &str) -> bool {
    fn normalized(text: &str) -> String {
        text.trim_start_matches('\u{feff}').replace("\r\n", "\n")
    }
    disk == editor || normalized(disk) == normalized(editor)
}

/// Local filesystem backend used by the CLI and as the default for headless
/// sessions.
#[derive(Debug, Default)]
pub struct LocalToolFileSystem {
    read_outside: AtomicBool,
    write_outside: AtomicBool,
    privacy_filter: AtomicBool,
    #[cfg(unix)]
    workspace_root: Option<PathBuf>,
    additional_roots: std::sync::RwLock<Arc<[PathBuf]>>,
    /// The checked-out task root, which can be above its working directory.
    host_task_checkout: Option<PathBuf>,
    #[cfg(target_os = "linux")]
    linux_task_files: Option<Arc<linux_task_files::TaskFiles>>,
}

impl LocalToolFileSystem {
    fn check_privacy_path(&self, path: &Path) -> Result<()> {
        if self.privacy_filter.load(Ordering::Acquire)
            && crate::privacy::is_privacy_protected_path(path)
        {
            bail!(
                "access denied: {} is protected by multi-user privacy policy",
                path.display()
            );
        }
        Ok(())
    }

    fn additional_root(&self, path: &Path) -> Option<PathBuf> {
        self.additional_roots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|root| starts_with_native(path, root))
            .max_by_key(|root| root.components().count())
            .cloned()
    }

    fn check_read_target(&self, path: PathBuf) -> Result<PathBuf> {
        self.check_privacy_path(&path)?;
        match &self.host_task_checkout {
            Some(checkout) => checked_task_read(&path, checkout),
            None => Ok(path),
        }
    }
}

impl ToolFileSystem for LocalToolFileSystem {
    fn set_additional_roots(&self, roots: Arc<[PathBuf]>) -> Result<()> {
        anyhow::ensure!(
            self.host_task_checkout.is_none() || roots.is_empty(),
            "a Host task uses its own checkout"
        );
        *self
            .additional_roots
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = roots;
        Ok(())
    }

    fn set_file_access(&self, read_outside: bool, write_outside: bool) {
        self.read_outside.store(read_outside, Ordering::Release);
        self.write_outside.store(write_outside, Ordering::Release);
    }

    fn set_privacy_filter(&self, enabled: bool) {
        self.privacy_filter.store(enabled, Ordering::Release);
    }

    fn local_path(&self, path: &ToolPath) -> Option<PathBuf> {
        // Preserve scoped path checks when grep opens a file from a walk.
        self.host_task_checkout.is_none().then(|| local_path(path))
    }

    fn resolve_existing<'a>(
        &'a self,
        root: &'a ToolPath,
        input: &'a str,
    ) -> ToolFileSystemFuture<'a, ToolPath> {
        Box::pin(async move {
            let root = local_path(root);
            let candidate = resolve_path(&root, input);
            self.check_privacy_path(&candidate)?;
            if let Some(checkout) = &self.host_task_checkout {
                ensure_inside_task(&normalize_absolute_path(&candidate), checkout)?;
            }
            let canonical = match candidate.canonicalize() {
                Ok(canonical) => canonical,
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    bail!("path not found: {input}");
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("resolve {}", candidate.display()));
                }
            };
            self.check_privacy_path(&canonical)?;
            if let Some(checkout) = &self.host_task_checkout {
                ensure_inside_task(&canonical, checkout)?;
            } else if !self.read_outside.load(Ordering::Acquire)
                && !starts_with_native(&canonical, &root)
                && self.additional_root(&canonical).is_none()
            {
                bail!("path escapes the working directory: {input}");
            }
            Ok(ToolPath::new(canonical.to_string_lossy().into_owned()))
        })
    }

    fn resolve_for_write<'a>(
        &'a self,
        root: &'a ToolPath,
        input: &'a str,
    ) -> ToolFileSystemFuture<'a, ToolPath> {
        Box::pin(async move {
            let root = local_path(root);
            let candidate = normalize_absolute_path(&resolve_path(&root, input));
            self.check_privacy_path(&candidate)?;
            let extra = self.additional_root(&candidate);
            let root = self
                .host_task_checkout
                .as_deref()
                .or(extra.as_deref())
                .unwrap_or(&root);
            let write_outside =
                self.host_task_checkout.is_none() && self.write_outside.load(Ordering::Acquire);
            // A lexically outside request is the only case an approved write may
            // leave the workspace for. Every lexically inside request must stay
            // canonically contained so an in-workspace symlink cannot redirect it.
            let requested_outside = !starts_with_native(&candidate, root);
            // A request that did not explicitly name `.vanora` was authorized
            // only as an ordinary workspace write; reject symlinks redirecting
            // it into project configuration.
            let requested_project_config =
                requested_outside || path_in_project_config(&candidate, root);
            if !write_outside && requested_outside {
                bail!("path escapes the working directory: {input}");
            }
            let parent = candidate
                .parent()
                .context("file path has no parent directory")?;
            let mut existing_ancestor = parent;
            while !existing_ancestor.exists() {
                existing_ancestor = existing_ancestor
                    .parent()
                    .context("file path has no existing parent directory")?;
            }
            let canonical_ancestor = existing_ancestor.canonicalize().with_context(|| {
                format!("resolve parent directory {}", existing_ancestor.display())
            })?;
            if !requested_outside && !starts_with_native(&canonical_ancestor, root) {
                bail!("path escapes the working directory: {input}");
            }
            if !requested_project_config && path_in_project_config(&canonical_ancestor, root) {
                bail!("path resolves into project configuration (.vanora): {input}");
            }

            let missing_parent = parent
                .strip_prefix(existing_ancestor)
                .context("resolve missing parent directory components")?;
            let canonical_parent =
                normalize_absolute_path(&canonical_ancestor.join(missing_parent));
            let file_name = candidate
                .file_name()
                .context("file path has no file name")?;
            let target = canonical_parent.join(file_name);
            self.check_privacy_path(&target)?;
            match fs::symlink_metadata(&target).await {
                Ok(_) => {
                    let canonical_target = fs::canonicalize(&target)
                        .await
                        .with_context(|| format!("resolve {}", target.display()))?;
                    self.check_privacy_path(&canonical_target)?;
                    if !requested_outside && !starts_with_native(&canonical_target, root) {
                        bail!("path escapes the working directory: {input}");
                    }
                    if !requested_project_config && path_in_project_config(&canonical_target, root)
                    {
                        bail!("path resolves into project configuration (.vanora): {input}");
                    }
                    Ok(ToolPath::new(
                        canonical_target.to_string_lossy().into_owned(),
                    ))
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    Ok(ToolPath::new(target.to_string_lossy().into_owned()))
                }
                Err(error) => Err(error).with_context(|| format!("inspect {}", target.display())),
            }
        })
    }

    fn prepare_write<'a>(
        &'a self,
        root: &'a ToolPath,
        path: &'a ToolPath,
    ) -> ToolFileSystemFuture<'a, ()> {
        Box::pin(async move {
            #[cfg(target_os = "linux")]
            if let Some(files) = self.linux_task_files.clone() {
                let path = local_path(path);
                return tokio::task::spawn_blocking(move || files.prepare_parent(&path, true))
                    .await
                    .context("prepare Host task write")?;
            }
            let root = local_path(root);
            let path = local_path(path);
            let extra = self.additional_root(&path);
            let root = self
                .host_task_checkout
                .as_deref()
                .or(extra.as_deref())
                .unwrap_or(&root);
            let write_outside =
                self.host_task_checkout.is_none() && self.write_outside.load(Ordering::Acquire);
            let parent = path.parent().context("file path has no parent directory")?;
            if !write_outside && !starts_with_native(&path, root) {
                bail!("path escapes the working directory: {}", path.display());
            }

            let mut existing_ancestor = parent;
            while let Err(error) = fs::symlink_metadata(existing_ancestor).await {
                if error.kind() != ErrorKind::NotFound {
                    return Err(error).with_context(|| {
                        format!("inspect parent directory {}", existing_ancestor.display())
                    });
                }
                existing_ancestor = existing_ancestor
                    .parent()
                    .context("file path has no existing parent directory")?;
            }

            let canonical_ancestor =
                fs::canonicalize(existing_ancestor).await.with_context(|| {
                    format!("resolve parent directory {}", existing_ancestor.display())
                })?;
            if canonical_ancestor.as_path() != existing_ancestor {
                bail!("path changed while preparing write: {}", path.display());
            }
            if !write_outside && !starts_with_native(&canonical_ancestor, root) {
                bail!("path escapes the working directory: {}", path.display());
            }
            let ancestor_metadata = fs::metadata(&canonical_ancestor)
                .await
                .with_context(|| format!("inspect {}", canonical_ancestor.display()))?;
            if !ancestor_metadata.is_dir() {
                bail!(
                    "parent path is not a directory: {}",
                    canonical_ancestor.display()
                );
            }

            let missing_parent = parent
                .strip_prefix(existing_ancestor)
                .context("resolve missing parent directory components")?;
            let mut current = canonical_ancestor;
            for component in missing_parent.components() {
                current.push(component.as_os_str());
                match fs::symlink_metadata(&current).await {
                    Ok(_) => {}
                    Err(error) if error.kind() == ErrorKind::NotFound => {
                        match fs::create_dir(&current).await {
                            Ok(()) => {}
                            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                            Err(error) => {
                                return Err(error).with_context(|| {
                                    format!("create parent directory {}", current.display())
                                });
                            }
                        }
                    }
                    Err(error) => {
                        return Err(error)
                            .with_context(|| format!("inspect {}", current.display()));
                    }
                }

                let canonical_component = fs::canonicalize(&current)
                    .await
                    .with_context(|| format!("resolve parent directory {}", current.display()))?;
                if canonical_component != current
                    || (!write_outside && !starts_with_native(&canonical_component, root))
                {
                    bail!(
                        "path changed or escapes the working directory: {}",
                        path.display()
                    );
                }
                let metadata = fs::metadata(&canonical_component)
                    .await
                    .with_context(|| format!("inspect {}", canonical_component.display()))?;
                if !metadata.is_dir() {
                    bail!(
                        "parent path is not a directory: {}",
                        canonical_component.display()
                    );
                }
            }

            match fs::symlink_metadata(&path).await {
                Ok(_) => {
                    let canonical_target = fs::canonicalize(&path)
                        .await
                        .with_context(|| format!("resolve {}", path.display()))?;
                    if canonical_target != path
                        || (!write_outside && !starts_with_native(&canonical_target, root))
                    {
                        bail!(
                            "path changed or escapes the working directory: {}",
                            path.display()
                        );
                    }
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("inspect {}", path.display()));
                }
            }
            Ok(())
        })
    }

    fn verify_write<'a>(
        &'a self,
        root: &'a ToolPath,
        path: &'a ToolPath,
    ) -> ToolFileSystemFuture<'a, ()> {
        Box::pin(async move {
            #[cfg(target_os = "linux")]
            if let Some(files) = self.linux_task_files.clone() {
                let path = local_path(path);
                return tokio::task::spawn_blocking(move || files.prepare_parent(&path, false))
                    .await
                    .context("verify Host task edit parent")?;
            }
            let root = local_path(root);
            let path = local_path(path);
            let extra = self.additional_root(&path);
            let root = self
                .host_task_checkout
                .as_deref()
                .or(extra.as_deref())
                .unwrap_or(&root);
            let write_outside =
                self.host_task_checkout.is_none() && self.write_outside.load(Ordering::Acquire);
            if !write_outside && !starts_with_native(&path, root) {
                bail!("path escapes the working directory: {}", path.display());
            }
            let parent = path.parent().context("file path has no parent directory")?;
            let canonical_parent = fs::canonicalize(parent)
                .await
                .with_context(|| format!("resolve parent directory {}", parent.display()))?;
            if canonical_parent != parent
                || (!write_outside && !starts_with_native(&canonical_parent, root))
            {
                bail!(
                    "path changed or escapes the working directory: {}",
                    path.display()
                );
            }
            match fs::symlink_metadata(&path).await {
                Ok(_) => {
                    let canonical_target = fs::canonicalize(&path)
                        .await
                        .with_context(|| format!("resolve {}", path.display()))?;
                    if canonical_target != path
                        || (!write_outside && !starts_with_native(&canonical_target, root))
                    {
                        bail!(
                            "path changed or escapes the working directory: {}",
                            path.display()
                        );
                    }
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("inspect {}", path.display()));
                }
            }
            Ok(())
        })
    }

    fn open_read<'a>(&'a self, path: &'a ToolPath) -> ToolFileSystemFuture<'a, ToolReadFile> {
        Box::pin(async move {
            let path = self.check_read_target(local_path(path))?;
            let file = fs::File::open(&path)
                .await
                .with_context(|| format!("open {} as UTF-8 text", path.display()))?;
            let metadata = file
                .metadata()
                .await
                .with_context(|| format!("inspect {}", path.display()))?;
            let size_at_open = (metadata.is_file() && metadata.len() > 0).then_some(metadata.len());
            Ok(ToolReadFile {
                reader: Box::new(file),
                size_at_open,
            })
        })
    }

    fn is_directory<'a>(&'a self, path: &'a ToolPath) -> ToolFileSystemFuture<'a, bool> {
        Box::pin(async move {
            let path = self.check_read_target(local_path(path))?;
            let metadata = fs::metadata(&path)
                .await
                .with_context(|| format!("inspect {}", path.display()))?;
            Ok(metadata.is_dir())
        })
    }

    fn read_directory_names<'a>(
        &'a self,
        path: &'a ToolPath,
        max_entries: usize,
        cancellation: &'a CancellationToken,
    ) -> ToolFileSystemFuture<'a, (Vec<String>, bool)> {
        Box::pin(async move {
            let path = self.check_read_target(local_path(path))?;
            let mut reader = tokio::select! {
                _ = cancellation.cancelled() => bail!("Operation aborted"),
                result = fs::read_dir(&path) => result
                    .with_context(|| format!("read directory {}", path.display()))?,
            };
            let mut names = Vec::new();
            let mut scanned = 0usize;
            loop {
                let entry = tokio::select! {
                    _ = cancellation.cancelled() => bail!("Operation aborted"),
                    result = reader.next_entry() => result
                        .with_context(|| format!("read directory {}", path.display()))?,
                };
                let Some(entry) = entry else {
                    return Ok((names, false));
                };
                if scanned >= max_entries {
                    return Ok((names, true));
                }
                scanned = scanned.saturating_add(1);
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
        })
    }

    fn join_path(&self, directory: &ToolPath, name: &str) -> ToolPath {
        ToolPath::new(
            local_path(directory)
                .join(name)
                .to_string_lossy()
                .into_owned(),
        )
    }

    fn read_directory<'a>(
        &'a self,
        path: &'a ToolPath,
        max_entries: usize,
        cancellation: &'a CancellationToken,
    ) -> ToolFileSystemFuture<'a, (Vec<ToolDirectoryEntry>, bool)> {
        Box::pin(async move {
            let path = self.check_read_target(local_path(path))?;
            let mut reader = tokio::select! {
                _ = cancellation.cancelled() => bail!("Operation aborted"),
                result = fs::read_dir(&path) => result
                    .with_context(|| format!("read directory {}", path.display()))?,
            };
            let mut entries = Vec::new();
            let mut scanned = 0usize;
            loop {
                let entry = tokio::select! {
                    _ = cancellation.cancelled() => bail!("Operation aborted"),
                    result = reader.next_entry() => result
                        .with_context(|| format!("read directory {}", path.display()))?,
                };
                let Some(entry) = entry else {
                    return Ok((entries, false));
                };
                if scanned >= max_entries {
                    return Ok((entries, true));
                }
                scanned = scanned.saturating_add(1);
                let name = entry.file_name().to_string_lossy().into_owned();
                // Pi's `ls` stats each child (following symlinks) to decide whether to append `/`.
                // DirEntry::metadata is symlink-aware and reports the link itself as non-directory.
                let entry_path = match self.check_read_target(entry.path()) {
                    Ok(path) => path,
                    Err(_) => continue,
                };
                let metadata = tokio::select! {
                    _ = cancellation.cancelled() => bail!("Operation aborted"),
                    result = fs::metadata(entry_path) => result,
                };
                let is_directory = match metadata {
                    Ok(metadata) => metadata.is_dir(),
                    Err(_) => continue,
                };
                entries.push(ToolDirectoryEntry { name, is_directory });
            }
        })
    }

    fn walk_entries<'a>(
        &'a self,
        root: &'a ToolPath,
        max_entries: usize,
    ) -> ToolFileSystemFuture<'a, ToolWalkResult> {
        Box::pin(async move {
            let visited = self
                .walk_entries_until(root, max_entries, Box::new(|_| ToolWalkAction::Include))
                .await?;
            Ok(ToolWalkResult {
                entries: visited.entries,
                truncated: visited.truncated,
            })
        })
    }

    fn walk_entries_until<'a>(
        &'a self,
        root: &'a ToolPath,
        max_entries: usize,
        mut visitor: Box<dyn FnMut(&ToolWalkEntry) -> ToolWalkAction + Send + 'static>,
    ) -> ToolFileSystemFuture<'a, ToolWalkVisitResult> {
        Box::pin(async move {
            let walk_cancellation = CancellationToken::new();
            let mut stream = self.walk_entries_stream(root, max_entries, &walk_cancellation);
            let mut result = ToolWalkVisitResult::default();
            while let Some(event) = stream.next().await {
                match event? {
                    ToolWalkStreamEvent::Entry(entry) => match visitor(&entry) {
                        ToolWalkAction::Skip => {}
                        ToolWalkAction::Include => result.entries.push(entry),
                        ToolWalkAction::Stop => {
                            result.visitor_stopped = true;
                            break;
                        }
                    },
                    ToolWalkStreamEvent::Finished { truncated } => {
                        result.truncated = truncated;
                        break;
                    }
                }
            }
            Ok(result)
        })
    }

    fn walk_entries_stream<'a>(
        &'a self,
        root: &'a ToolPath,
        max_entries: usize,
        cancellation: &'a CancellationToken,
    ) -> ToolWalkStream<'a> {
        let root = local_path(root);
        let host_task_checkout = self.host_task_checkout.clone();
        let privacy_filter = self.privacy_filter.load(Ordering::Acquire);
        let cancellation = cancellation.clone();
        // Entries cross to the async side in batches, so the walk does not pay
        // a channel handoff per entry. A small queue still stops the walk soon
        // after the consumer drops the stream.
        let (sender, receiver) = tokio::sync::mpsc::channel::<Vec<ToolWalkEntry>>(2);
        let worker = tokio::task::spawn_blocking(move || -> Result<bool> {
            let walk_root = match &host_task_checkout {
                Some(checkout) => checked_task_read(&root, checkout)?,
                None => root,
            };
            if privacy_filter && crate::privacy::is_privacy_protected_path(&walk_root) {
                bail!(
                    "access denied: {} is protected by multi-user privacy policy",
                    walk_root.display()
                );
            }
            // The ignore crate requires a Git repository before applying
            // .gitignore by default. Pi applies ignore files in plain
            // directories too, so only require Git when an ancestor has one.
            let follow_parent_ignores = host_task_checkout.is_none();
            let require_git = follow_parent_ignores && has_git_ancestor(&walk_root);
            let walker = ignore::WalkBuilder::new(&walk_root)
                .hidden(false)
                .git_ignore(true)
                .git_global(follow_parent_ignores)
                .git_exclude(follow_parent_ignores)
                .ignore(true)
                .parents(follow_parent_ignores)
                .require_git(require_git)
                .filter_entry(move |entry| {
                    entry.file_name() != std::ffi::OsStr::new(".git")
                        && !(privacy_filter
                            && crate::privacy::is_privacy_protected_path(entry.path()))
                })
                .build();
            let mut scanned_entries = 0usize;
            let mut truncated = false;
            let mut batch = Vec::with_capacity(WALK_STREAM_BATCH_ENTRIES);
            let mut failure = None;
            for entry in walker {
                if sender.is_closed() {
                    return Ok(false);
                }
                if cancellation.is_cancelled() {
                    failure = Some(anyhow::anyhow!("Operation aborted"));
                    break;
                }
                let entry = entry
                    .with_context(|| format!("walk workspace search root {}", walk_root.display()));
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        failure = Some(error);
                        break;
                    }
                };
                if entry.path() == walk_root {
                    continue;
                }
                // Count every visited entry, including symlinks and special
                // files that are filtered out below, so the cap bounds actual
                // traversal work instead of only returned candidates.
                if scanned_entries >= max_entries {
                    truncated = true;
                    break;
                }
                scanned_entries = scanned_entries.saturating_add(1);
                let Some(file_type) = entry.file_type() else {
                    continue;
                };
                // Symlinks are listed as entries but never followed: the
                // target can be outside the configured workspace. Content
                // searches skip them, while find may report their path.
                if !file_type.is_file() && !file_type.is_dir() && !file_type.is_symlink() {
                    continue;
                }
                let relative_path = entry
                    .path()
                    .strip_prefix(&walk_root)
                    .unwrap_or(entry.path())
                    .to_string_lossy()
                    .replace('\\', "/");
                batch.push(ToolWalkEntry {
                    path: ToolPath::new(entry.path().to_string_lossy().into_owned()),
                    relative_path,
                    is_directory: file_type.is_dir(),
                    is_symlink: file_type.is_symlink(),
                });
                if batch.len() >= WALK_STREAM_BATCH_ENTRIES {
                    let full = std::mem::replace(
                        &mut batch,
                        Vec::with_capacity(WALK_STREAM_BATCH_ENTRIES),
                    );
                    if sender.blocking_send(full).is_err() {
                        return Ok(false);
                    }
                }
            }
            // Deliver the entries walked before the outcome, including an
            // error, so the stream still reports every visited entry first.
            if !batch.is_empty() && sender.blocking_send(batch).is_err() {
                return Ok(false);
            }
            if let Some(error) = failure {
                return Err(error);
            }
            if cancellation.is_cancelled() {
                bail!("Operation aborted");
            }
            Ok(truncated)
        });
        let stream = stream::unfold(
            (
                receiver,
                Some(worker),
                Vec::<ToolWalkEntry>::new().into_iter(),
            ),
            |(mut receiver, worker, mut batch)| async move {
                loop {
                    if let Some(entry) = batch.next() {
                        let event: Result<ToolWalkStreamEvent> =
                            Ok(ToolWalkStreamEvent::Entry(entry));
                        return Some((event, (receiver, worker, batch)));
                    }
                    match receiver.recv().await {
                        Some(next) => batch = next.into_iter(),
                        None => break,
                    }
                }
                let worker = worker?;
                let event = worker
                    .await
                    .context("workspace search worker failed")
                    .and_then(|result| result)
                    .map(|truncated| ToolWalkStreamEvent::Finished { truncated });
                Some((event, (receiver, None, batch)))
            },
        );
        Box::pin(stream)
    }

    fn read_text<'a>(&'a self, path: &'a ToolPath) -> ToolFileSystemFuture<'a, String> {
        Box::pin(async move {
            #[cfg(target_os = "linux")]
            if let Some(files) = self.linux_task_files.clone() {
                let path = local_path(path);
                return tokio::task::spawn_blocking(move || files.read_text(&path))
                    .await
                    .context("read Host task edit target")?;
            }
            let path = self.check_read_target(local_path(path))?;
            #[cfg(unix)]
            {
                let workspace_root = self.workspace_root.clone();
                let host_task_checkout = self.host_task_checkout.clone();
                tokio::task::spawn_blocking(move || {
                    read_text_nofollow(
                        &path,
                        workspace_root.as_deref(),
                        host_task_checkout.as_deref(),
                    )
                })
                .await
                .context("read text file worker failed")?
            }
            #[cfg(not(unix))]
            {
                let bytes = fs::read(&path)
                    .await
                    .with_context(|| format!("read {} as text", path.display()))?;
                Ok(String::from_utf8_lossy(&bytes).into_owned())
            }
        })
    }

    fn write<'a>(&'a self, path: &'a ToolPath, contents: Vec<u8>) -> ToolFileSystemFuture<'a, ()> {
        Box::pin(async move {
            let path = local_path(path);
            #[cfg(target_os = "linux")]
            if let Some(files) = self.linux_task_files.clone() {
                return tokio::task::spawn_blocking(move || files.write(&path, &contents))
                    .await
                    .context("write Host task file")?;
            }
            #[cfg(unix)]
            {
                let workspace_root = self.workspace_root.clone();
                let additional_roots = self
                    .additional_roots
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let host_task_checkout = self.host_task_checkout.clone();
                let write_outside =
                    host_task_checkout.is_none() && self.write_outside.load(Ordering::Acquire);
                tokio::task::spawn_blocking(move || {
                    write_file_nofollow(
                        &path,
                        &contents,
                        workspace_root.as_deref(),
                        &additional_roots,
                        host_task_checkout.as_deref(),
                        write_outside,
                    )
                })
                .await
                .context("write file worker failed")?
            }
            #[cfg(not(unix))]
            fs::write(&path, contents)
                .await
                .with_context(|| format!("write {}", path.display()))
        })
    }

    fn create_private<'a>(
        &'a self,
        root: &'a ToolPath,
        path: &'a ToolPath,
        contents: Vec<u8>,
        cancellation: &'a [&'a CancellationToken],
    ) -> ToolFileSystemFuture<'a, ()> {
        Box::pin(async move {
            anyhow::ensure!(
                self.host_task_checkout.is_none(),
                "private desktop artifacts require a foreground workspace"
            );
            let cancelled = || cancellation.iter().any(|token| token.is_cancelled());
            anyhow::ensure!(!cancelled(), "Operation aborted");
            self.prepare_write(root, path).await?;
            let destination = local_path(path);
            let parent = destination
                .parent()
                .context("artifact path has no parent")?
                .to_path_buf();
            let file = tokio::task::spawn_blocking(move || -> Result<_> {
                use std::io::Write as _;

                let mut file = tempfile::NamedTempFile::new_in(parent)?;
                file.write_all(&contents)?;
                Ok(file)
            })
            .await
            .context("prepare desktop artifact file")??;
            self.verify_write(root, path).await?;
            anyhow::ensure!(!cancelled(), "Operation aborted");
            file.persist_noclobber(&destination)
                .with_context(|| format!("create {}", destination.display()))?;
            Ok(())
        })
    }

    fn display_path(&self, root: &ToolPath, path: &ToolPath) -> String {
        let root = local_path(root);
        let path = local_path(path);
        // A canonical Windows root keeps its `\\?\` prefix, which paths from
        // other sources (such as LSP file URIs) do not carry.
        path.strip_prefix(&root)
            .or_else(|_| dunce::simplified(&path).strip_prefix(dunce::simplified(&root)))
            .unwrap_or(&path)
            .display()
            .to_string()
    }
}

fn local_path(path: &ToolPath) -> PathBuf {
    PathBuf::from(path.as_str())
}

pub(crate) fn task_path_within_checkout(cwd: &Path, checkout: &Path, input: &str) -> bool {
    starts_with_native(
        &normalize_absolute_path(&resolve_path(cwd, input)),
        checkout,
    )
}

/// Give an absolute tool path the same policy name as its workspace-relative
/// spelling. Keep paths with parent traversal on the outside approval route.
pub(crate) fn workspace_relative_absolute_path(root: &Path, input: &str) -> Option<PathBuf> {
    let input = normalize_tool_path_with_home(input, None);
    let path = dunce::simplified(Path::new(&input));
    if !path.is_absolute() {
        return None;
    }
    let relative = path.strip_prefix(dunce::simplified(root)).ok()?;
    relative
        .components()
        .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
        // Keep a literal leading `@` in the relative name from being stripped
        // again by the permission rule matcher.
        .then(|| Path::new(".").join(relative))
}

fn starts_with_native(path: &Path, root: &Path) -> bool {
    dunce::simplified(path).starts_with(dunce::simplified(root))
}

fn path_in_project_config(path: &Path, root: &Path) -> bool {
    let Ok(relative) = dunce::simplified(path).strip_prefix(dunce::simplified(root)) else {
        return false;
    };
    relative.components().any(|component| {
        matches!(
            component,
            Component::Normal(name) if name.to_string_lossy().eq_ignore_ascii_case(".vanora")
        )
    })
}

#[cfg(unix)]
fn open_verified_parent(
    path: &Path,
    require_canonical_match: bool,
) -> Result<(rustix::fd::OwnedFd, PathBuf, std::ffi::OsString)> {
    #[cfg(target_os = "linux")]
    use std::os::fd::AsRawFd as _;

    use rustix::fs::{CWD, FileType, Mode, OFlags, fstat, openat, stat};

    let parent = path.parent().context("file path has no parent directory")?;
    let file_name = path
        .file_name()
        .context("file path has no file name")?
        .to_os_string();
    // Open the parent directory without following a symlinked leaf parent.
    let parent_fd = openat(
        CWD,
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .with_context(|| format!("open parent directory {}", parent.display()))?;
    let opened_stat = fstat(&parent_fd)
        .with_context(|| format!("inspect parent directory {}", parent.display()))?;
    anyhow::ensure!(
        FileType::from_raw_mode(opened_stat.st_mode) == FileType::Directory,
        "parent path is not a directory: {}",
        parent.display()
    );

    #[cfg(target_os = "linux")]
    let canonical_parent = std::fs::read_link(format!("/proc/self/fd/{}", parent_fd.as_raw_fd()))
        .or_else(|_| parent.canonicalize())
        .with_context(|| format!("resolve parent directory {}", parent.display()))?;
    #[cfg(not(target_os = "linux"))]
    let canonical_parent = parent
        .canonicalize()
        .with_context(|| format!("resolve parent directory {}", parent.display()))?;

    let canonical_stat = stat(&canonical_parent).with_context(|| {
        format!(
            "inspect canonical parent directory {}",
            canonical_parent.display()
        )
    })?;
    anyhow::ensure!(
        opened_stat.st_dev == canonical_stat.st_dev && opened_stat.st_ino == canonical_stat.st_ino,
        "parent directory changed before operation: {}",
        path.display()
    );
    if require_canonical_match && dunce::simplified(&canonical_parent) != dunce::simplified(parent)
    {
        bail!(
            "parent directory changed or traverses a symlink: {}",
            path.display()
        );
    }
    Ok((parent_fd, canonical_parent, file_name))
}

#[cfg(unix)]
fn read_text_nofollow(
    path: &Path,
    workspace_root: Option<&Path>,
    host_task_checkout: Option<&Path>,
) -> Result<String> {
    use std::{fs::File, io::Read as _};

    use rustix::fs::{AtFlags, FileType, Mode, OFlags, fstat, openat, statat};

    let (parent_fd, canonical_parent, file_name) = open_verified_parent(
        path,
        workspace_root.is_some() || host_task_checkout.is_some(),
    )?;
    let verified_target = canonical_parent.join(&file_name);
    if crate::permissions::is_protected_path(&verified_target) {
        bail!("path is protected by permission policy (.git or .env)");
    }
    if let Some(checkout) = host_task_checkout {
        ensure_inside_task(&canonical_parent, checkout)?;
    }

    let inspected = statat(&parent_fd, &file_name, AtFlags::SYMLINK_NOFOLLOW)
        .with_context(|| format!("read {} as text", path.display()))?;
    anyhow::ensure!(
        FileType::from_raw_mode(inspected.st_mode) == FileType::RegularFile,
        "read target must be a regular file (refusing symlink or special file): {}",
        path.display()
    );
    let handle = openat(
        &parent_fd,
        &file_name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .with_context(|| format!("read {} as text", path.display()))?;
    let opened = fstat(&handle).with_context(|| format!("inspect {}", path.display()))?;
    anyhow::ensure!(
        FileType::from_raw_mode(opened.st_mode) == FileType::RegularFile,
        "read target must be a regular file: {}",
        path.display()
    );
    anyhow::ensure!(
        opened.st_dev == inspected.st_dev && opened.st_ino == inspected.st_ino,
        "file changed as it was opened: {}",
        path.display()
    );
    let mut file = File::from(handle);
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .with_context(|| format!("read {} as text", path.display()))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(unix)]
fn write_file_nofollow(
    path: &Path,
    contents: &[u8],
    workspace_root: Option<&Path>,
    additional_roots: &[PathBuf],
    host_task_checkout: Option<&Path>,
    write_outside: bool,
) -> Result<()> {
    use std::{fs::File, io::Write as _};

    use rustix::{
        fs::{AtFlags, FileType, Mode, OFlags, fstat, openat, statat},
        io::Errno,
    };

    let (parent_fd, canonical_parent, file_name) = open_verified_parent(
        path,
        workspace_root.is_some() || host_task_checkout.is_some(),
    )?;
    let verified_target = canonical_parent.join(&file_name);
    if crate::permissions::is_protected_path(&verified_target) {
        bail!("path is protected by permission policy (.git or .env)");
    }

    if let Some(checkout) = host_task_checkout {
        ensure_inside_task(&canonical_parent, checkout)?;
        if path_in_project_config(&verified_target, checkout) {
            bail!(
                "path resolves into project configuration (.vanora): {}",
                path.display()
            );
        }
    } else if !write_outside && let Some(root) = workspace_root {
        let matched_root = additional_roots
            .iter()
            .filter(|extra| starts_with_native(&canonical_parent, extra))
            .max_by_key(|extra| extra.components().count())
            .map(PathBuf::as_path)
            .or_else(|| starts_with_native(&canonical_parent, root).then_some(root));
        let Some(matched_root) = matched_root else {
            bail!("path escapes the working directory: {}", path.display());
        };
        if path_in_project_config(&verified_target, matched_root) {
            bail!(
                "path resolves into project configuration (.vanora): {}",
                path.display()
            );
        }
    }

    // Open the leaf relative to parent_fd without following symlinks so a leaf
    // symlink swap after path verification cannot redirect the write.
    let flags = OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let (handle, inspected) = match statat(&parent_fd, &file_name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(inspected) => {
            anyhow::ensure!(
                FileType::from_raw_mode(inspected.st_mode) == FileType::RegularFile,
                "write target must be a regular file (refusing symlink or special file): {}",
                path.display()
            );
            // Truncation belongs after the opened inode has passed every check.
            (
                openat(&parent_fd, &file_name, flags, Mode::empty())
                    .with_context(|| format!("write {}", path.display()))?,
                Some(inspected),
            )
        }
        Err(Errno::NOENT) => (
            openat(
                &parent_fd,
                &file_name,
                flags | OFlags::CREATE | OFlags::EXCL,
                Mode::from_bits_truncate(0o666),
            )
            .with_context(|| format!("write {}", path.display()))?,
            None,
        ),
        Err(error) => {
            return Err(anyhow::Error::from(error))
                .with_context(|| format!("write {}", path.display()));
        }
    };
    let opened = fstat(&handle).with_context(|| format!("inspect {}", path.display()))?;
    anyhow::ensure!(
        FileType::from_raw_mode(opened.st_mode) == FileType::RegularFile,
        "write target must be a regular file: {}",
        path.display()
    );
    if let Some(inspected) = inspected {
        anyhow::ensure!(
            opened.st_dev == inspected.st_dev && opened.st_ino == inspected.st_ino,
            "file changed as it was opened: {}",
            path.display()
        );
    }
    let mut file = File::from(handle);
    file.set_len(0)
        .with_context(|| format!("write {}", path.display()))?;
    file.write_all(contents)
        .with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

fn ensure_inside_task(path: &Path, checkout: &Path) -> Result<()> {
    anyhow::ensure!(
        starts_with_native(path, checkout),
        "path escapes the Host task checkout: {}",
        path.display()
    );
    Ok(())
}

fn checked_task_read(path: &Path, checkout: &Path) -> Result<PathBuf> {
    ensure_inside_task(path, checkout)?;
    let canonical = path
        .canonicalize()
        .with_context(|| format!("resolve {}", path.display()))?;
    ensure_inside_task(&canonical, checkout)?;
    Ok(canonical)
}

fn resolve_path(root: &Path, path: &str) -> PathBuf {
    let path = normalize_tool_path(path);
    let path = Path::new(&path);
    if path.is_absolute() {
        path.to_owned()
    } else {
        root.join(path)
    }
}

/// Normalize the path forms Pi accepts before containment is checked: Unicode
/// space variants, a leading `@` from CLI-style file arguments, and `~` home
/// expansion.
fn normalize_tool_path(input: &str) -> String {
    normalize_tool_path_with_home(input, home_directory().as_deref())
}

fn normalize_tool_path_with_home(input: &str, home: Option<&Path>) -> String {
    let mut normalized = input
        .chars()
        .map(|ch| {
            if matches!(
                ch,
                '\u{00a0}' | '\u{2000}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}'
            ) {
                ' '
            } else {
                ch
            }
        })
        .collect::<String>();
    if normalized.starts_with('@') {
        normalized.remove(0);
    }
    if let Some(home) = home {
        if normalized == "~" {
            return home.to_string_lossy().into_owned();
        }
        if let Some(suffix) = normalized.strip_prefix("~/") {
            return home.join(suffix).to_string_lossy().into_owned();
        }
        #[cfg(windows)]
        if let Some(suffix) = normalized.strip_prefix("~\\") {
            return home.join(suffix).to_string_lossy().into_owned();
        }
    }
    normalized
}

fn home_directory() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn has_git_ancestor(path: &Path) -> bool {
    let mut current = Some(path);
    while let Some(directory) = current {
        if directory.join(".git").exists() {
            return true;
        }
        current = directory.parent();
    }
    false
}

fn normalize_absolute_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() && !path.is_absolute() {
                    normalized.push(component.as_os_str());
                }
            }
        }
    }
    normalized
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_paths_normalize_pi_input_forms() {
        let home = Path::new("/home/tester");
        assert_eq!(
            normalize_tool_path_with_home("@notes.txt", Some(home)),
            "notes.txt"
        );
        assert_eq!(
            normalize_tool_path_with_home("~/notes.txt", Some(home)),
            home.join("notes.txt").to_string_lossy()
        );
        assert_eq!(
            normalize_tool_path_with_home("dir\u{00a0}name.txt", Some(home)),
            "dir name.txt"
        );
        assert_eq!(
            normalize_tool_path_with_home("dir\u{3000}name.txt", Some(home)),
            "dir name.txt"
        );
    }

    #[tokio::test]
    async fn resolve_for_write_accepts_at_prefix_and_unicode_spaces() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let target = root.join("unicode name.txt");
        fs::write(&target, "content").await?;
        let file_system = LocalToolFileSystem::default();
        let root = ToolPath::new(root.to_string_lossy().into_owned());
        let resolved = file_system
            .resolve_for_write(&root, "@unicode\u{00a0}name.txt")
            .await?;
        assert_eq!(resolved.as_str(), target.canonicalize()?.to_string_lossy());
        Ok(())
    }

    #[tokio::test]
    async fn file_access_controls_paths_outside_the_workspace() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("workspace");
        fs::create_dir(&root).await?;
        let outside = directory.path().join("outside.txt");
        fs::write(&outside, "outside").await?;
        let workspace = ToolWorkspace::local(&root)?;
        let outside_path = outside.to_string_lossy().into_owned();
        assert!(
            workspace
                .file_system
                .resolve_existing(&workspace.root, &outside_path)
                .await
                .is_err()
        );
        workspace.set_file_access(true, true);
        assert!(
            workspace
                .file_system
                .resolve_existing(&workspace.root, &outside_path)
                .await
                .is_ok()
        );
        let written = directory.path().join("written.txt");
        assert!(
            workspace
                .file_system
                .resolve_for_write(&workspace.root, &written.to_string_lossy())
                .await
                .is_ok()
        );
        workspace.set_file_access(false, false);
        assert!(
            workspace
                .file_system
                .resolve_existing(&workspace.root, &outside_path)
                .await
                .is_err()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlinked_parent_cannot_redirect_a_write_outside_the_workspace() -> Result<()> {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir()?;
        let base = directory.path().canonicalize()?;
        let root = base.join("workspace");
        let outside = base.join("outside");
        fs::create_dir(&root).await?;
        fs::create_dir(&outside).await?;
        fs::write(outside.join("existing.txt"), "outside\n").await?;
        symlink(&outside, root.join("link"))?;

        let workspace = ToolWorkspace::local(&root)?;
        workspace.set_file_access(true, true);

        // A lexically inside path must stay canonically contained even when the
        // approval policy could grant an outside write. The symlink makes the
        // new-file and overwrite destinations canonical outside paths.
        for path in ["link/new.txt", "link/existing.txt"] {
            let error = workspace
                .file_system
                .resolve_for_write(&workspace.root, path)
                .await
                .map(|_| ())
                .expect_err("a symlinked parent must not resolve outside the workspace");
            assert!(
                error
                    .to_string()
                    .contains("path escapes the working directory"),
                "{path}: {error}"
            );
        }
        assert!(!outside.join("new.txt").exists());
        assert_eq!(
            fs::read_to_string(outside.join("existing.txt")).await?,
            "outside\n"
        );
        Ok(())
    }

    #[tokio::test]
    async fn walk_entries_applies_gitignore_outside_a_git_repository() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        assert!(!root.join(".git").exists());
        fs::write(root.join(".gitignore"), "ignored.txt\n").await?;
        fs::write(root.join("ignored.txt"), "ignored").await?;
        fs::write(root.join("kept.txt"), "kept").await?;

        let file_system = LocalToolFileSystem::default();
        let root = ToolPath::new(root.to_string_lossy().into_owned());
        let walk = file_system.walk_entries(&root, 100).await?;
        let paths = walk
            .entries
            .iter()
            .map(|entry| entry.relative_path.as_str())
            .collect::<Vec<_>>();
        assert!(paths.contains(&"kept.txt"), "walked paths: {paths:?}");
        assert!(!paths.contains(&"ignored.txt"), "walked paths: {paths:?}");
        Ok(())
    }

    #[tokio::test]
    async fn walk_stream_delivers_every_batched_entry_before_finishing() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let file_count = WALK_STREAM_BATCH_ENTRIES * 2 + 7;
        for index in 0..file_count {
            fs::write(root.join(format!("file-{index:04}.txt")), "content").await?;
        }
        let file_system = LocalToolFileSystem::default();
        let root = ToolPath::new(root.to_string_lossy().into_owned());
        let cancellation = CancellationToken::new();

        for (max_entries, expected_entries, expected_truncated) in [
            (file_count + 1, file_count, false),
            (
                WALK_STREAM_BATCH_ENTRIES + 3,
                WALK_STREAM_BATCH_ENTRIES + 3,
                true,
            ),
        ] {
            let mut stream = file_system.walk_entries_stream(&root, max_entries, &cancellation);
            let mut entries = 0usize;
            let mut finished = None;
            while let Some(event) = stream.next().await {
                match event? {
                    ToolWalkStreamEvent::Entry(_) => {
                        assert!(finished.is_none(), "entry after the walk finished");
                        entries += 1;
                    }
                    ToolWalkStreamEvent::Finished { truncated } => finished = Some(truncated),
                }
            }
            assert_eq!(entries, expected_entries);
            assert_eq!(finished, Some(expected_truncated));
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn leaf_symlink_swap_in_local_write_is_rejected() -> Result<()> {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir()?;
        let base = directory.path().canonicalize()?;
        let root = base.join("workspace");
        let outside = base.join("outside");
        fs::create_dir(&root).await?;
        fs::create_dir(&outside).await?;
        let victim = outside.join("victim.txt");
        fs::write(&victim, "original").await?;

        let workspace = ToolWorkspace::local(&root)?;
        workspace.set_file_access(true, true);
        let files = &workspace.file_system;

        let target = files
            .resolve_for_write(&workspace.root, "notes.txt")
            .await?;
        files.prepare_write(&workspace.root, &target).await?;
        files.write(&target, b"initial".to_vec()).await?;
        assert_eq!(files.read_text(&target).await?, "initial");

        // Swap the verified regular file for a symlink before writing or reading.
        files.verify_write(&workspace.root, &target).await?;
        fs::remove_file(root.join("notes.txt")).await?;
        symlink(&victim, root.join("notes.txt"))?;
        assert!(files.write(&target, b"pwned".to_vec()).await.is_err());
        assert!(files.read_text(&target).await.is_err());
        assert_eq!(fs::read_to_string(&victim).await?, "original");

        // Swap a previously absent leaf for a symlink before creation.
        let fresh = files
            .resolve_for_write(&workspace.root, "fresh.txt")
            .await?;
        files.prepare_write(&workspace.root, &fresh).await?;
        symlink(&victim, root.join("fresh.txt"))?;
        assert!(files.write(&fresh, b"pwned".to_vec()).await.is_err());
        assert_eq!(fs::read_to_string(&victim).await?, "original");

        // Swap a parent directory for a symlink after verification.
        let nested = files
            .resolve_for_write(&workspace.root, "sub/file.txt")
            .await?;
        files.prepare_write(&workspace.root, &nested).await?;
        fs::remove_dir(root.join("sub")).await?;
        symlink(&outside, root.join("sub"))?;
        assert!(files.write(&nested, b"pwned".to_vec()).await.is_err());
        assert!(!outside.join("file.txt").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_into_project_config_is_rejected_by_resolve_for_write() -> Result<()> {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?.join("workspace");
        fs::create_dir_all(root.join(".vanora")).await?;
        fs::write(root.join(".vanora/mcp.json"), "{}\n").await?;
        symlink(".vanora", root.join("cfg"))?;
        symlink(".vanora/mcp.json", root.join("alias.json"))?;

        let workspace = ToolWorkspace::local(&root)?;
        workspace.set_file_access(true, true);

        for path in ["cfg/mcp.json", "cfg/new.json", "alias.json"] {
            let error = workspace
                .file_system
                .resolve_for_write(&workspace.root, path)
                .await
                .err()
                .unwrap_or_else(|| panic!("{path} must not resolve into .vanora"));
            assert!(error.to_string().contains(".vanora"), "{path}: {error}");
        }

        // Explicitly naming `.vanora` still resolves so approved OutsideSandbox edits work.
        let explicit = workspace
            .file_system
            .resolve_for_write(&workspace.root, ".vanora/mcp.json")
            .await?;
        assert_eq!(
            explicit.as_str(),
            root.join(".vanora/mcp.json").to_string_lossy()
        );
        Ok(())
    }
}
