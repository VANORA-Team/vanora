//! Native filesystem implementation for command-line and headless sessions.

mod missing_path;
#[cfg(test)]
pub(super) mod tests;

use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, Result, bail};
use futures_util::{StreamExt, stream};
use tokio::fs;

use crate::runtime::{CancellationToken, sandbox::resources::FileDenials};

#[cfg(target_os = "linux")]
use super::linux_task_files;
#[cfg(unix)]
use super::verified_io::{read_file_nofollow, write_file_nofollow};
use super::{
    ToolDirectoryEntry, ToolFileSystem, ToolFileSystemFuture, ToolPath, ToolReadFile,
    ToolWalkAction, ToolWalkEntry, ToolWalkResult, ToolWalkStream, ToolWalkStreamEvent,
    ToolWalkVisitResult,
    paths::{
        PathNotFound, checked_task_read, ensure_inside_task, has_git_ancestor,
        normalize_absolute_path, path_in_project_config, resolve_path, starts_with_native,
    },
};
use missing_path::Surroundings;

/// Walk entries sent from the local walker to its stream in one handoff.
const WALK_STREAM_BATCH_ENTRIES: usize = 256;

/// Local filesystem backend used by the CLI and as the default for headless
/// sessions.
#[derive(Debug, Default)]
pub struct LocalToolFileSystem {
    read_outside: AtomicBool,
    write_outside: AtomicBool,
    privacy_filter: AtomicBool,
    denials: Arc<FileDenials>,
    #[cfg(unix)]
    workspace_root: Option<PathBuf>,
    additional_roots: std::sync::RwLock<Arc<[PathBuf]>>,
    /// The checked-out task root, which can be above its working directory.
    host_task_checkout: Option<PathBuf>,
    #[cfg(target_os = "linux")]
    linux_task_files: Option<Arc<linux_task_files::TaskFiles>>,
}

impl LocalToolFileSystem {
    pub(super) fn for_workspace(root: &Path, host_task_checkout: Option<&Path>) -> Result<Self> {
        Ok(Self {
            denials: Arc::new(FileDenials::load(root)?),
            #[cfg(unix)]
            workspace_root: Some(root.to_path_buf()),
            host_task_checkout: host_task_checkout.map(Path::to_path_buf),
            #[cfg(target_os = "linux")]
            linux_task_files: host_task_checkout
                .map(linux_task_files::TaskFiles::open)
                .transpose()?
                .map(Arc::new),
            ..Self::default()
        })
    }

    fn check_privacy_path(&self, path: &Path) -> Result<()> {
        if self.privacy_filter.load(Ordering::Acquire)
            && crate::runtime::privacy::is_privacy_protected_path(path)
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
        self.denials.check_read(&path)?;
        match &self.host_task_checkout {
            Some(checkout) => checked_task_read(&path, checkout),
            None => Ok(path),
        }
    }

    /// Apply the rules that decide whether a canonical path may be read.
    fn check_resolved_read(&self, canonical: &Path, root: &Path, input: &str) -> Result<()> {
        self.check_privacy_path(canonical)?;
        self.denials.check_read(canonical)?;
        if let Some(checkout) = &self.host_task_checkout {
            ensure_inside_task(canonical, checkout)?;
        } else if !self.read_outside.load(Ordering::Acquire)
            && !starts_with_native(canonical, root)
            && self.additional_root(canonical).is_none()
        {
            bail!("path escapes the working directory: {input}");
        }
        Ok(())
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

    fn with_own_access(&self) -> Option<Arc<dyn ToolFileSystem>> {
        let copy = |setting: &AtomicBool| AtomicBool::new(setting.load(Ordering::Acquire));
        let additional_roots = self
            .additional_roots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        Some(Arc::new(Self {
            read_outside: copy(&self.read_outside),
            write_outside: copy(&self.write_outside),
            privacy_filter: copy(&self.privacy_filter),
            denials: Arc::clone(&self.denials),
            #[cfg(unix)]
            workspace_root: self.workspace_root.clone(),
            additional_roots: std::sync::RwLock::new(additional_roots),
            host_task_checkout: self.host_task_checkout.clone(),
            #[cfg(target_os = "linux")]
            linux_task_files: self.linux_task_files.clone(),
        }))
    }

    fn local_path(&self, path: &ToolPath) -> Option<PathBuf> {
        // Preserve scoped path checks when grep opens a file from a walk.
        let path = local_path(path);
        (self.host_task_checkout.is_none() && self.denials.check_read(&path).is_ok())
            .then_some(path)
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
            self.denials.check_read(&candidate)?;
            if let Some(checkout) = &self.host_task_checkout {
                ensure_inside_task(&normalize_absolute_path(&candidate), checkout)?;
            }
            let canonical = match candidate.canonicalize() {
                Ok(canonical) => canonical,
                // Unix reports a path that continues below a file as
                // `NotADirectory`, Windows as `NotFound`.
                Err(error)
                    if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
                {
                    // An existing path outside the readable folders is refused
                    // as such. Giving a missing one the same answer hides which
                    // of them exist.
                    let surroundings = Surroundings {
                        files: self,
                        root: &root,
                        may_read: &|_| true,
                    };
                    if surroundings.exclude(&normalize_absolute_path(&candidate)) {
                        bail!("path escapes the working directory: {input}");
                    }
                    return Err(PathNotFound(input.to_owned()).into());
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("resolve {}", candidate.display()));
                }
            };
            self.check_resolved_read(&canonical, &root, input)?;
            Ok(ToolPath::new(canonical.to_string_lossy().into_owned()))
        })
    }

    fn describe_missing<'a>(
        &'a self,
        root: &'a ToolPath,
        input: &'a str,
        may_read: &'a (dyn Fn(&str) -> bool + Send + Sync),
    ) -> ToolFileSystemFuture<'a, String> {
        Box::pin(async move {
            let root = local_path(root);
            let target = normalize_absolute_path(&resolve_path(&root, input));
            let surroundings = Surroundings {
                files: self,
                root: &root,
                may_read,
            };
            Ok(surroundings.describe(input, &target).await)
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
            self.denials.check_write(&candidate)?;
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
            self.denials.check_write(&target)?;
            match fs::symlink_metadata(&target).await {
                Ok(_) => {
                    let canonical_target = fs::canonicalize(&target)
                        .await
                        .with_context(|| format!("resolve {}", target.display()))?;
                    self.check_privacy_path(&canonical_target)?;
                    self.denials.check_write(&canonical_target)?;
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
            let path = local_path(path);
            self.denials.check_write(&path)?;
            #[cfg(target_os = "linux")]
            if let Some(files) = self.linux_task_files.clone() {
                return tokio::task::spawn_blocking(move || files.prepare_parent(&path, true))
                    .await
                    .context("prepare Host task write")?;
            }
            let root = local_path(root);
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
            let path = local_path(path);
            self.denials.check_write(&path)?;
            #[cfg(target_os = "linux")]
            if let Some(files) = self.linux_task_files.clone() {
                return tokio::task::spawn_blocking(move || files.prepare_parent(&path, false))
                    .await
                    .context("verify Host task edit parent")?;
            }
            let root = local_path(root);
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
            if let Ok(metadata) = fs::metadata(&path).await {
                // Windows refuses to open a directory with an error that looks
                // like a permission problem, and Unix opens it but fails the
                // first read. Report both the same way.
                if metadata.is_dir() {
                    bail!("read target is a directory: {}", path.display());
                }
                // Opening a named pipe for reading blocks until a writer appears,
                // which would wedge this tool call and its blocking-pool thread.
                // Refuse the pipe up front; character devices such as /dev/null
                // and /proc files keep their usual non-blocking read behavior.
                #[cfg(unix)]
                {
                    use std::os::unix::fs::FileTypeExt as _;
                    if metadata.file_type().is_fifo() {
                        bail!("read target is a named pipe: {}", path.display());
                    }
                }
            }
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
                if self.check_read_target(entry.path()).is_ok() {
                    names.push(entry.file_name().to_string_lossy().into_owned());
                }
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
                    ToolWalkStreamEvent::Finished {
                        truncated,
                        unreadable,
                    } => {
                        result.truncated = truncated;
                        result.unreadable = unreadable;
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
        let denials = Arc::clone(&self.denials);
        let cancellation = cancellation.clone();
        // Entries cross to the async side in batches, so the walk does not pay
        // a channel handoff per entry. A small queue still stops the walk soon
        // after the consumer drops the stream.
        let (sender, receiver) = tokio::sync::mpsc::channel::<Vec<ToolWalkEntry>>(2);
        let worker = tokio::task::spawn_blocking(move || -> Result<(bool, usize)> {
            let walk_root = match &host_task_checkout {
                Some(checkout) => checked_task_read(&root, checkout)?,
                None => root,
            };
            denials.check_read(&walk_root)?;
            if privacy_filter && crate::runtime::privacy::is_privacy_protected_path(&walk_root) {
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
                        && denials.check_read(entry.path()).is_ok()
                        && !(privacy_filter
                            && crate::runtime::privacy::is_privacy_protected_path(entry.path()))
                })
                .build();
            let mut scanned_entries = 0usize;
            let mut truncated = false;
            let mut unreadable = 0usize;
            let mut batch = Vec::with_capacity(WALK_STREAM_BATCH_ENTRIES);
            let mut failure = None;
            for entry in walker {
                if sender.is_closed() {
                    return Ok((false, unreadable));
                }
                if cancellation.is_cancelled() {
                    failure = Some(anyhow::anyhow!("Operation aborted"));
                    break;
                }
                let entry = match entry {
                    Ok(entry) if entry.path() == walk_root => continue,
                    Ok(entry) => Some(entry),
                    // Without the search root itself there is nothing to search.
                    Err(error) if error.depth() == Some(0) => {
                        failure = Some(anyhow::Error::new(error).context(format!(
                            "walk workspace search root {}",
                            walk_root.display()
                        )));
                        break;
                    }
                    // This concerns no entry, but a pattern in an ignore file
                    // above the root that has no meaning.
                    Err(error) if error.depth().is_none() => continue,
                    Err(_) => None,
                };
                // Count every visited entry, including unreadable ones,
                // symlinks and special files that are filtered out below, so
                // the cap bounds actual traversal work instead of only
                // returned candidates.
                if scanned_entries >= max_entries {
                    truncated = true;
                    break;
                }
                scanned_entries = scanned_entries.saturating_add(1);
                let Some(entry) = entry else {
                    unreadable += 1;
                    continue;
                };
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
                        return Ok((false, unreadable));
                    }
                }
            }
            // Deliver the entries walked before the outcome, including an
            // error, so the stream still reports every visited entry first.
            if !batch.is_empty() && sender.blocking_send(batch).is_err() {
                return Ok((false, unreadable));
            }
            if let Some(error) = failure {
                return Err(error);
            }
            if cancellation.is_cancelled() {
                bail!("Operation aborted");
            }
            Ok((truncated, unreadable))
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
                    .map(|(truncated, unreadable)| ToolWalkStreamEvent::Finished {
                        truncated,
                        unreadable,
                    });
                Some((event, (receiver, None, batch)))
            },
        );
        Box::pin(stream)
    }

    fn read_for_change<'a>(&'a self, path: &'a ToolPath) -> ToolFileSystemFuture<'a, Vec<u8>> {
        Box::pin(async move {
            #[cfg(target_os = "linux")]
            if let Some(files) = self.linux_task_files.clone() {
                let path = local_path(path);
                self.denials.check_read(&path)?;
                return tokio::task::spawn_blocking(move || files.read(&path))
                    .await
                    .context("read Host task edit target")?;
            }
            let path = self.check_read_target(local_path(path))?;
            #[cfg(unix)]
            {
                let workspace_root = self.workspace_root.clone();
                let host_task_checkout = self.host_task_checkout.clone();
                tokio::task::spawn_blocking(move || {
                    read_file_nofollow(
                        &path,
                        workspace_root.as_deref(),
                        host_task_checkout.as_deref(),
                    )
                })
                .await
                .context("read text file worker failed")?
            }
            #[cfg(not(unix))]
            fs::read(&path)
                .await
                .with_context(|| format!("read {} as text", path.display()))
        })
    }

    fn write<'a>(&'a self, path: &'a ToolPath, contents: Vec<u8>) -> ToolFileSystemFuture<'a, ()> {
        Box::pin(async move {
            let path = local_path(path);
            self.denials.check_write(&path)?;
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

    /// Move a file with a rename, so its inode, mode, and timestamps survive.
    ///
    /// Both parents are rechecked first: a directory swapped in after path
    /// resolution could otherwise redirect either end outside the workspace.
    fn rename<'a>(
        &'a self,
        root: &'a ToolPath,
        from: &'a ToolPath,
        to: &'a ToolPath,
        cancellation: &'a CancellationToken,
    ) -> ToolFileSystemFuture<'a, ()> {
        Box::pin(async move {
            let from = local_path(from);
            let to = local_path(to);
            self.denials.check_write(&from)?;
            self.denials.check_write(&to)?;
            self.check_privacy_path(&from)?;
            self.check_privacy_path(&to)?;
            if self.host_task_checkout.is_some() {
                bail!("a Host task workspace does not support moving files");
            }
            let root = local_path(root);
            let write_outside = self.write_outside.load(Ordering::Acquire);
            for path in [&from, &to] {
                let base = self.additional_root(path);
                let base = base.as_deref().unwrap_or(&root);
                if !write_outside && !starts_with_native(path, base) {
                    bail!("path escapes the working directory: {}", path.display());
                }
            }
            for path in [&from, &to] {
                let parent = path.parent().context("file path has no parent directory")?;
                let canonical_parent = fs::canonicalize(parent)
                    .await
                    .with_context(|| format!("resolve parent directory {}", parent.display()))?;
                if canonical_parent != parent {
                    bail!("path changed before moving: {}", path.display());
                }
            }
            if cancellation.is_cancelled() {
                bail!("Operation aborted");
            }
            fs::rename(&from, &to)
                .await
                .with_context(|| format!("move {} to {}", from.display(), to.display()))
        })
    }

    /// Delete a file the caller has already resolved for writing and locked.
    ///
    /// A Host task checkout only exposes delegated read and write operations, so
    /// deleting there fails instead of reaching the host filesystem directly.
    fn remove<'a>(
        &'a self,
        root: &'a ToolPath,
        path: &'a ToolPath,
        cancellation: &'a CancellationToken,
    ) -> ToolFileSystemFuture<'a, ()> {
        Box::pin(async move {
            let path = local_path(path);
            self.denials.check_write(&path)?;
            self.check_privacy_path(&path)?;
            if self.host_task_checkout.is_some() {
                bail!("a Host task workspace does not support deleting files");
            }
            let root = local_path(root);
            let extra = self.additional_root(&path);
            let base = extra.as_deref().unwrap_or(&root);
            if !self.write_outside.load(Ordering::Acquire) && !starts_with_native(&path, base) {
                bail!("path escapes the working directory: {}", path.display());
            }
            if cancellation.is_cancelled() {
                bail!("Operation aborted");
            }
            let parent = path.parent().context("file path has no parent directory")?;
            // Recheck the parent so a directory swapped in after path resolution
            // cannot redirect the deletion outside the workspace.
            let canonical_parent = fs::canonicalize(parent)
                .await
                .with_context(|| format!("resolve parent directory {}", parent.display()))?;
            if canonical_parent != parent {
                bail!("path changed before deleting: {}", path.display());
            }
            fs::remove_file(&path)
                .await
                .with_context(|| format!("delete {}", path.display()))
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
            let mut file = tokio::task::spawn_blocking(move || -> Result<_> {
                use std::io::Write as _;

                let mut file = tempfile::NamedTempFile::new_in(parent)?;
                file.write_all(&contents)?;
                Ok(file)
            })
            .await
            .context("prepare desktop artifact file")??;
            let mut retry = crate::file_replace::Retry::default();
            loop {
                // The folder can be swapped and the permission withdrawn while another program
                // has the new file open, so check both before each attempt.
                self.verify_write(root, path).await?;
                anyhow::ensure!(!cancelled(), "Operation aborted");
                match file.persist_noclobber(&destination) {
                    Err(error) if retry.after(&destination, &error.error) => file = error.file,
                    result => {
                        result.with_context(|| format!("create {}", destination.display()))?;
                        return Ok(());
                    }
                }
            }
        })
    }

    fn display_path(&self, root: &ToolPath, path: &ToolPath) -> String {
        let root = local_path(root);
        let path = local_path(path);
        // A canonical Windows root keeps its `\\?\` prefix, which paths from
        // other sources (such as LSP file URIs) do not carry.
        let Ok(relative) = path
            .strip_prefix(&root)
            .or_else(|_| dunce::simplified(&path).strip_prefix(dunce::simplified(&root)))
        else {
            return dunce::simplified(&path).display().to_string();
        };
        let relative = relative.display().to_string();
        // `/` works in every tool and shell on Windows, and needs no escaping
        // in JSON arguments. On Unix a backslash belongs to the file name.
        #[cfg(windows)]
        let relative = relative.replace('\\', "/");
        if relative.is_empty() {
            ".".to_owned()
        } else if relative.starts_with(['@', '~']) {
            // Path resolution strips a leading `@` and expands `~`, so these
            // names only resolve to themselves behind an explicit `./`.
            format!("./{relative}")
        } else {
            relative
        }
    }
}

fn local_path(path: &ToolPath) -> PathBuf {
    PathBuf::from(path.as_str())
}
