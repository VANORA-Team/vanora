//! Filesystem execution boundary used by the built-in file tools.
//!
//! Tool handlers own Vanora's arguments, permissions, and output formatting. A
//! ToolFileSystem owns path resolution and file access, so a headless host can
//! provide an executor-backed filesystem without changing those tool contracts.

#[cfg(target_os = "linux")]
mod linux_task_files;
mod local;
mod paths;
mod read_state;
#[cfg(unix)]
mod verified_io;
mod workspace;

use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
};

use anyhow::{Result, bail};
use futures_util::{StreamExt, stream, stream::BoxStream};
use tokio::io::AsyncRead;

use crate::runtime::CancellationToken;

pub use local::LocalToolFileSystem;
pub(crate) use paths::{
    PathNotFound, resolved_workspace_path, task_path_within_checkout,
    workspace_relative_absolute_path,
};
pub(crate) use read_state::{EditReadStatus, stream_existing_file_sha256};
pub use workspace::ToolWorkspace;

#[cfg(test)]
pub(crate) use local::tests::link_directory;

/// Boxed future used to keep ToolFileSystem object-safe.
pub type ToolFileSystemFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// Read a frontend's current text buffer for a path resolved by the core.
pub trait EditorBuffers: Send + Sync {
    /// Return `None` when there is no frontend buffer to consult.
    fn read_text<'a>(&'a self, path: &'a Path) -> ToolFileSystemFuture<'a, Option<String>>;
}
/// Incremental recursive search events. `Finished` is sent after all entries
/// have been visited. It reports whether the configured walk cap was exceeded,
/// and how many files and folders were skipped because they cannot be read.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ToolWalkStreamEvent {
    Entry(ToolWalkEntry),
    Finished { truncated: bool, unreadable: usize },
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

/// Decode a file whose whole text is written back after a change.
///
/// Anything but valid UTF-8 is an error. Decoding a file in another encoding
/// replaces the characters that are not ASCII, and writing the result back
/// would destroy them throughout the file, far away from the change.
pub(crate) fn editable_text(contents: Vec<u8>) -> Result<String> {
    String::from_utf8(contents).map_err(|error| {
        anyhow::anyhow!(
            "the file is not valid UTF-8 (first invalid byte at offset {}). Writing it back as text would destroy the characters it stores in another encoding, so nothing was changed. Use a shell command that keeps the encoding, such as a script that replaces the bytes.",
            error.utf8_error().valid_up_to()
        )
    })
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
    /// Files and folders that were skipped because they cannot be read.
    pub unreadable: usize,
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

    /// A handle to the same files with its own [`Self::set_file_access`] and
    /// [`Self::set_privacy_filter`] settings, which start out as they are here.
    ///
    /// The default is for backends without such settings, which can be shared.
    fn with_own_access(&self) -> Option<Arc<dyn ToolFileSystem>> {
        None
    }

    /// Resolve an existing user path and enforce workspace containment.
    fn resolve_existing<'a>(
        &'a self,
        root: &'a ToolPath,
        input: &'a str,
    ) -> ToolFileSystemFuture<'a, ToolPath>;

    /// Describe what exists around a path that [`Self::resolve_existing`]
    /// reported missing, as lines that each start with a line break.
    ///
    /// `may_read` holds the session's rules for `read` and takes a path as
    /// [`Self::display_path`] spells it. The description must be the same as if
    /// the entries it refuses did not exist, so apply it before choosing what
    /// to name. The default describes nothing.
    fn describe_missing<'a>(
        &'a self,
        _root: &'a ToolPath,
        _input: &'a str,
        _may_read: &'a (dyn Fn(&str) -> bool + Send + Sync),
    ) -> ToolFileSystemFuture<'a, String> {
        Box::pin(async { Ok(String::new()) })
    }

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
                        unreadable: 0,
                    }));
                    events
                }
                Err(error) => vec![Err(error)],
            }
        };
        Box::pin(stream::once(events).flat_map(stream::iter))
    }

    /// Read the exact bytes of an existing file that is about to be changed.
    ///
    /// The caller resolved the path for writing. Backends that can tell should
    /// refuse a path that has become a link or a special file since then.
    fn read_for_change<'a>(&'a self, path: &'a ToolPath) -> ToolFileSystemFuture<'a, Vec<u8>>;

    /// Read an existing text file for exact-match editing, which later writes
    /// the whole text back. A file that is not valid UTF-8 is refused, because
    /// it would not survive that.
    fn read_text<'a>(&'a self, path: &'a ToolPath) -> ToolFileSystemFuture<'a, String> {
        Box::pin(async move { editable_text(self.read_for_change(path).await?) })
    }

    /// Replace a file's contents.
    fn write<'a>(&'a self, path: &'a ToolPath, contents: Vec<u8>) -> ToolFileSystemFuture<'a, ()>;

    /// Move a file, keeping its bytes and its mode.
    ///
    /// Callers resolve both paths for writing, prepare the destination's parent,
    /// and hold both mutation locks. A backend that cannot move has to refuse:
    /// falling back to a copy would silently drop the source's mode and leave
    /// two copies when a delete fails.
    fn rename<'a>(
        &'a self,
        _root: &'a ToolPath,
        _from: &'a ToolPath,
        _to: &'a ToolPath,
        _cancellation: &'a CancellationToken,
    ) -> ToolFileSystemFuture<'a, ()> {
        Box::pin(async { bail!("this tool filesystem does not support moving files") })
    }

    /// Remove a regular file.
    ///
    /// A patch that deletes files must not half-apply, so a backend that cannot
    /// delete has to refuse instead of leaving the file behind. Callers hold the
    /// path's mutation lock and have already resolved the path for writing.
    fn remove<'a>(
        &'a self,
        _root: &'a ToolPath,
        _path: &'a ToolPath,
        _cancellation: &'a CancellationToken,
    ) -> ToolFileSystemFuture<'a, ()> {
        Box::pin(async { bail!("this tool filesystem does not support deleting files") })
    }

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
    ///
    /// Models copy results into later calls, so resolving the returned text
    /// against the same `root` must lead back to `path`.
    fn display_path(&self, root: &ToolPath, path: &ToolPath) -> String;
}
