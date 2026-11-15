//! Filesystem execution boundary used by the built-in file tools.
//!
//! Tool handlers own Pi's arguments, permissions, and output formatting. A
//! ToolFileSystem owns path resolution and file access, so a headless host can
//! provide an executor-backed filesystem without changing those tool contracts.

use std::{
    future::Future,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
    pin::Pin,
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use tokio::{fs, io::AsyncRead};

/// Boxed future used to keep ToolFileSystem object-safe.
pub type ToolFileSystemFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// A path understood by the selected tool filesystem.
///
/// Local implementations use an absolute native path. Other implementations
/// may use an executor URI or another opaque identifier.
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

/// Filesystem operations required by Pi's read, write, and edit tools.
///
/// The root is the configured tool workspace. Implementations must keep all
/// resolved paths inside that workspace and enforce symlink policy themselves.
pub trait ToolFileSystem: Send + Sync {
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

    /// Resolve an existing user path and enforce workspace containment.
    fn resolve_existing<'a>(
        &'a self,
        root: &'a ToolPath,
        input: &'a str,
    ) -> ToolFileSystemFuture<'a, ToolPath>;

    /// Resolve a write destination, creating missing parent directories when
    /// that matches the selected tool policy.
    fn resolve_for_write<'a>(
        &'a self,
        root: &'a ToolPath,
        input: &'a str,
    ) -> ToolFileSystemFuture<'a, ToolPath>;

    /// Open a file as a bounded stream.
    fn open_read<'a>(&'a self, path: &'a ToolPath) -> ToolFileSystemFuture<'a, ToolReadFile>;

    /// Read an existing UTF-8 text file for exact-match editing.
    fn read_text<'a>(&'a self, path: &'a ToolPath) -> ToolFileSystemFuture<'a, String>;

    /// Replace a file's contents.
    fn write<'a>(&'a self, path: &'a ToolPath, contents: Vec<u8>) -> ToolFileSystemFuture<'a, ()>;

    /// Format a resolved path for a tool result.
    fn display_path(&self, root: &ToolPath, path: &ToolPath) -> String;
}

/// Filesystem scope shared by a session's built-in file tools.
#[derive(Clone)]
pub struct ToolWorkspace {
    pub(crate) file_system: Arc<dyn ToolFileSystem>,
    pub(crate) root: ToolPath,
}

impl ToolWorkspace {
    /// Construct a workspace backed by a custom local or remote filesystem.
    pub fn new(root: ToolPath, file_system: Arc<dyn ToolFileSystem>) -> Self {
        Self { file_system, root }
    }

    /// Construct the default local filesystem workspace.
    pub fn local(root: impl AsRef<Path>) -> Result<Self> {
        let root = root
            .as_ref()
            .canonicalize()
            .with_context(|| format!("resolve tool directory {}", root.as_ref().display()))?;
        if !root.is_dir() {
            bail!("tool directory {} is not a directory", root.display());
        }
        Ok(Self::new(
            ToolPath::new(root.to_string_lossy().into_owned()),
            Arc::new(LocalToolFileSystem),
        ))
    }

    pub(crate) async fn scoped_to(&self, local_root: &Path) -> Result<Self> {
        let root = self.file_system.scope_to(&self.root, local_root).await?;
        Ok(Self {
            file_system: Arc::clone(&self.file_system),
            root,
        })
    }
}

/// Local filesystem backend used by the CLI and as the default for headless
/// sessions.
#[derive(Clone, Copy, Debug, Default)]
pub struct LocalToolFileSystem;

impl ToolFileSystem for LocalToolFileSystem {
    fn resolve_existing<'a>(
        &'a self,
        root: &'a ToolPath,
        input: &'a str,
    ) -> ToolFileSystemFuture<'a, ToolPath> {
        Box::pin(async move {
            let root = local_path(root);
            let candidate = resolve_path(&root, input);
            let canonical = candidate
                .canonicalize()
                .with_context(|| format!("resolve {}", candidate.display()))?;
            if !canonical.starts_with(&root) {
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
            if !candidate.starts_with(&root) {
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
            if !canonical_ancestor.starts_with(&root) {
                bail!("path escapes the working directory: {input}");
            }

            fs::create_dir_all(parent)
                .await
                .with_context(|| format!("create parent directory {}", parent.display()))?;
            let canonical_parent = fs::canonicalize(parent)
                .await
                .with_context(|| format!("resolve parent directory {}", parent.display()))?;
            if !canonical_parent.starts_with(&root) {
                bail!("path escapes the working directory: {input}");
            }
            let file_name = candidate
                .file_name()
                .context("file path has no file name")?;
            let target = canonical_parent.join(file_name);
            match fs::symlink_metadata(&target).await {
                Ok(_) => {
                    let canonical_target = fs::canonicalize(&target)
                        .await
                        .with_context(|| format!("resolve {}", target.display()))?;
                    if !canonical_target.starts_with(&root) {
                        bail!("path escapes the working directory: {input}");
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

    fn open_read<'a>(&'a self, path: &'a ToolPath) -> ToolFileSystemFuture<'a, ToolReadFile> {
        Box::pin(async move {
            let path = local_path(path);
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

    fn read_text<'a>(&'a self, path: &'a ToolPath) -> ToolFileSystemFuture<'a, String> {
        Box::pin(async move {
            let path = local_path(path);
            fs::read_to_string(&path)
                .await
                .with_context(|| format!("read {} as UTF-8 text", path.display()))
        })
    }

    fn write<'a>(&'a self, path: &'a ToolPath, contents: Vec<u8>) -> ToolFileSystemFuture<'a, ()> {
        Box::pin(async move {
            let path = local_path(path);
            fs::write(&path, contents)
                .await
                .with_context(|| format!("write {}", path.display()))
        })
    }

    fn display_path(&self, root: &ToolPath, path: &ToolPath) -> String {
        let root = local_path(root);
        let path = local_path(path);
        path.strip_prefix(&root)
            .unwrap_or(&path)
            .display()
            .to_string()
    }
}

fn local_path(path: &ToolPath) -> PathBuf {
    PathBuf::from(path.as_str())
}

fn resolve_path(root: &Path, path: &str) -> PathBuf {
    let path = Path::new(path);
    if path.is_absolute() {
        path.to_owned()
    } else {
        root.join(path)
    }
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
