//! Workspace checkpoints stored in a private Git object store.
//!
//! A checkpoint records the files a tool sees inside one workspace: tracked and
//! untracked files under the scope, their exact permission bits, and the Git
//! position they were captured at. Contents live in a bare, hash-only
//! repository owned by Vanora rather than in the project repository, so
//! capturing never touches the project index, refs, or history.
//!
//! Capture is deliberately conservative. Paths that permission policy
//! protects, paths a caller excludes, nested worktrees and repositories,
//! symbolic links, hard-linked files, special files, oversized files, and
//! paths denied by the permission rules handed to [`WorkspaceSnapshots::with_rules`]
//! are never read. Policy-checked paths are listed in the capture as excluded,
//! while paths whose content simply cannot be represented are recorded as
//! omitted fingerprints so a later comparison can report that they changed.
//! Storage is bounded per worktree repository.

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    path::{Component, Path, PathBuf},
    process::{Command, Output, Stdio},
    time::{Duration, SystemTime},
};
use tempfile::{NamedTempFile, tempdir_in};

use crate::{
    file_replace::Retry,
    runtime::{
        permissions::{PermissionCall, PermissionRules, is_protected_path},
        sandbox::resources::FileDenials,
    },
};

const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_SNAPSHOT_BYTES: u64 = 512 * 1024 * 1024;
const MAX_SNAPSHOT_PATHS: usize = 100_000;
const MAX_PREVIEW_BYTES: usize = 8 * 1024;
const MAX_RETAINED_SNAPSHOTS: usize = 256;
const MAX_STORE_KIB: u64 = 2 * 1024 * 1024;
const MAX_SNAPSHOT_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// A workspace whose files can be captured into private Git objects.
#[derive(Clone, Debug)]
pub(crate) struct WorkspaceSnapshots {
    root: PathBuf,
    scope: PathBuf,
    directory: PathBuf,
    pub(crate) key: String,
    rules: PermissionRules,
    denials: std::sync::Arc<FileDenials>,
}

/// A workspace lock, released on drop.
pub(crate) struct WorkspaceLock(File);

impl Drop for WorkspaceLock {
    fn drop(&mut self) {
        // A concurrently spawned process can still hold a duplicate descriptor until exec.
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

/// One captured workspace state.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Capture {
    pub(crate) tree: String,
    pub(crate) position: GitPosition,
    pub(crate) incomplete: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    omitted: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    excluded: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    permissions: BTreeMap<String, u32>,
}

impl Capture {
    pub(crate) fn same_files(&self, other: &Self) -> bool {
        self.tree == other.tree && self.permissions == other.permissions
    }

    /// The first path whose unrepresentable state differs between captures.
    pub(crate) fn changed_omission(&self, other: &Self) -> Option<String> {
        self.omitted
            .keys()
            .chain(other.omitted.keys())
            .find(|path| self.omitted.get(*path) != other.omitted.get(*path))
            .map(|path| format!("Unsupported workspace path changed: {path}"))
    }

    /// The first path that swapped between captured and policy-excluded state.
    ///
    /// Excluded paths can be read neither at capture nor at restore, so a
    /// caller that cannot represent the exclusion must treat the capture pair
    /// as unusable instead of silently restoring around it.
    pub(crate) fn changed_exclusion(&self, other: &Self) -> Option<String> {
        self.excluded
            .keys()
            .chain(other.excluded.keys())
            .find(|path| self.excluded.get(*path) != other.excluded.get(*path))
            .map(|path| format!("Excluded workspace path changed: {path}"))
    }

    pub(crate) fn pack(mut self) -> PackedCapture {
        let mut modes = BTreeMap::<u32, Vec<String>>::new();
        for (path, mode) in std::mem::take(&mut self.permissions) {
            modes.entry(mode).or_default().push(path);
        }
        PackedCapture {
            snapshot: self,
            modes: modes.into_iter().collect(),
        }
    }
}

/// Git tree modes are the default. Store exact permission exceptions grouped by mode.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PackedCapture {
    #[serde(flatten)]
    snapshot: Capture,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) modes: Vec<(u32, Vec<String>)>,
}

impl PackedCapture {
    pub(crate) fn unpack(mut self) -> Capture {
        self.snapshot.permissions = self
            .modes
            .into_iter()
            .flat_map(|(mode, paths)| paths.into_iter().map(move |path| (path, mode)))
            .collect();
        self.snapshot
    }
}

/// One captured version of a file inside the private object store.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileVersion {
    pub(crate) oid: String,
    permissions: u32,
}

impl FileVersion {
    fn mode(&self) -> &'static str {
        if self.permissions & 0o100 != 0 {
            "100755"
        } else {
            "100644"
        }
    }
}

/// The project repository commit and branch, when one is checked out.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GitPosition {
    pub(crate) head: Option<String>,
    pub(crate) branch: Option<String>,
}

/// The project index and commit state of one path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GitPath {
    pub(crate) head: Option<String>,
    pub(crate) index: Option<String>,
    pub(crate) unmerged: bool,
}

impl WorkspaceSnapshots {
    /// Locate the Git worktree containing `scope` and its private store under `storage`.
    ///
    /// Returns `None` when the scope is not inside a Git worktree or Git is
    /// unavailable, because a workspace without a repository has no place to
    /// anchor checkpoints.
    pub(crate) fn discover(scope: PathBuf, storage: &Path) -> Result<Option<Self>> {
        let result = source(&scope)
            .args(["rev-parse", "--show-toplevel"])
            .output();
        let output = match result {
            Ok(output) if output.status.success() => output,
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("locate Git workspace"),
        };
        let scope = scope.canonicalize()?;
        let root = PathBuf::from(output_line(output.stdout)?).canonicalize()?;
        ensure!(
            scope.starts_with(&root),
            "tool workspace is outside Git worktree"
        );
        let mut hash = Sha256::new();
        hash.update(root.as_os_str().as_encoded_bytes());
        hash.update([0]);
        hash.update(scope.as_os_str().as_encoded_bytes());
        let key = hex(&hash.finalize());
        // The store is keyed by worktree root so every scope in one worktree
        // shares and bounds the same retained history.
        let mut hash = Sha256::new();
        hash.update(root.as_os_str().as_encoded_bytes());
        let directory = storage.join("worktrees").join(hex(&hash.finalize()));
        Ok(Some(Self {
            root,
            denials: std::sync::Arc::new(FileDenials::load(&scope)?),
            scope,
            directory,
            key,
            rules: PermissionRules::default(),
        }))
    }

    /// Skip paths these permission rules deny, exactly as file tools would.
    pub(crate) fn with_rules(mut self, rules: PermissionRules) -> Self {
        self.rules = rules;
        self
    }

    /// Protect Git objects against concurrent pruning and serialize restore and batch registration.
    pub(crate) fn lock_store(&self) -> Result<WorkspaceLock> {
        let lock = self.open_lock("workspace.lock")?;
        fs2::FileExt::lock_exclusive(&lock).context("lock workspace snapshot store")?;
        Ok(WorkspaceLock(lock))
    }

    /// Check whether there is an active tool batch while holding the store lock.
    pub(crate) fn try_idle(&self) -> Result<Option<WorkspaceLock>> {
        let lock = self.open_lock("active.lock")?;
        match fs2::FileExt::try_lock_exclusive(&lock) {
            Ok(()) => Ok(Some(WorkspaceLock(lock))),
            Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
                Ok(None)
            }
            Err(error) => Err(error).context("check for active workspace tool batches"),
        }
    }

    pub(crate) fn mark_active(&self) -> Result<WorkspaceLock> {
        let lock = self.open_lock("active.lock")?;
        fs2::FileExt::lock_shared(&lock).context("register active workspace tool batch")?;
        Ok(WorkspaceLock(lock))
    }

    pub(crate) fn overlap_marker(&self) -> PathBuf {
        self.directory.join("overlap")
    }

    fn open_lock(&self, name: &str) -> Result<File> {
        create_private_dir(&self.directory)?;
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.directory.join(name))
            .with_context(|| format!("open workspace checkpoint lock {name}"))
    }

    /// A restore journal path callers may use to make a restore resumable.
    pub(crate) fn journal(&self) -> PathBuf {
        self.directory.join("restore.json")
    }

    fn repo(&self) -> PathBuf {
        self.directory.join("objects.git")
    }

    fn ensure_repo(&self) -> Result<()> {
        let repo = self.repo();
        if !repo.join("HEAD").exists() {
            // Hash-only storage keeps blob ids independent of the project
            // repository format, so a SHA-1 project still yields SHA-256 oids.
            checked(
                git()
                    .args([
                        "init",
                        "--bare",
                        "--quiet",
                        "--template=",
                        "--object-format=sha256",
                    ])
                    .arg(&repo)
                    .output()?,
                "initialize snapshot repository",
            )?;
        }
        Ok(())
    }

    fn snapshot_git(&self) -> Command {
        let mut command = git();
        command
            .args(["-c", "core.fsync=loose-object,reference"])
            .arg("--git-dir")
            .arg(self.repo());
        command
    }

    pub(crate) fn position(&self) -> Result<GitPosition> {
        let head = optional_line(
            source(&self.root)
                .args(["rev-parse", "--verify", "--quiet", "HEAD"])
                .output()?,
        )?;
        let branch = optional_line(
            source(&self.root)
                .args(["symbolic-ref", "--quiet", "HEAD"])
                .output()?,
        )?;
        Ok(GitPosition { head, branch })
    }

    pub(crate) fn git_paths(
        &self,
        position: &GitPosition,
        paths: &BTreeSet<&str>,
    ) -> Result<BTreeMap<String, GitPath>> {
        let mut head = position
            .head
            .as_deref()
            .map(|head| self.source_tree_paths(head, paths))
            .transpose()?
            .unwrap_or_default();
        let mut files = paths
            .iter()
            .map(|&path| {
                (
                    path.to_owned(),
                    GitPath {
                        head: head.remove(path),
                        index: None,
                        unmerged: false,
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();
        let output = checked(
            source(&self.root)
                .args(["ls-files", "--stage", "-z"])
                .output()?,
            "inspect project index",
        )?;
        for entry in nul_records(&output) {
            let Some((header, path)) = std::str::from_utf8(entry)
                .ok()
                .and_then(|entry| entry.split_once('\t'))
            else {
                continue;
            };
            let Some(file) = files.get_mut(path) else {
                continue;
            };
            let (object, stage) = header
                .rsplit_once(' ')
                .context("invalid project index entry")?;
            if stage == "0" {
                file.index = Some(object.to_owned());
            } else {
                file.unmerged = true;
            }
        }
        Ok(files)
    }

    pub(crate) fn source_tree_paths(
        &self,
        head: &str,
        paths: &BTreeSet<&str>,
    ) -> Result<BTreeMap<String, String>> {
        ensure!(valid_oid(head), "invalid project commit");
        let output = checked(
            source(&self.root)
                .args(["ls-tree", "-r", "-z", head])
                .output()?,
            "inspect project commit",
        )?;
        let mut files = BTreeMap::new();
        for entry in nul_records(&output) {
            let Some((header, path)) = std::str::from_utf8(entry)
                .ok()
                .and_then(|entry| entry.split_once('\t'))
            else {
                continue;
            };
            if !paths.contains(path) {
                continue;
            }
            let mut fields = header.split(' ');
            let mode = fields.next().context("invalid project tree mode")?;
            let oid = fields.nth(1).context("invalid project tree object")?;
            files.insert(path.to_owned(), format!("{mode} {oid}"));
        }
        Ok(files)
    }

    /// Capture the workspace scope into the private object store.
    pub(crate) fn capture(&self) -> Result<Capture> {
        self.ensure_repo()?;
        let position = self.position()?;
        let candidates = checked(
            source(&self.scope)
                .args([
                    "ls-files",
                    "--cached",
                    "--others",
                    "--exclude-standard",
                    "--full-name",
                    "-z",
                    "--",
                    ".",
                ])
                .output()?,
            "list snapshot paths",
        )?;
        let tracked = checked(
            source(&self.scope)
                .args(["ls-files", "--stage", "--full-name", "-z", "--", "."])
                .output()?,
            "find submodule boundaries",
        )?;
        let submodules = nul_records(&tracked)
            .filter_map(|entry| {
                entry.strip_prefix(b"160000 ").and_then(|entry| {
                    entry
                        .iter()
                        .position(|byte| *byte == b'\t')
                        .map(|tab| &entry[tab + 1..])
                })
            })
            .collect::<BTreeSet<_>>();
        let mut index_entries = Vec::new();
        let mut incomplete = None;
        let mut omitted = BTreeMap::new();
        let mut excluded = BTreeMap::new();
        let mut permissions = BTreeMap::new();
        let mut total = 0_u64;
        for (count, raw) in nul_records(&candidates)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .enumerate()
        {
            if count == MAX_SNAPSHOT_PATHS {
                incomplete
                    .get_or_insert_with(|| "Workspace has too many snapshot paths".to_owned());
                break;
            }
            // A submodule is a nested repository with its own history; its
            // contents are never copied into this checkpoint.
            if submodules.contains(raw) {
                continue;
            }
            let Ok(path) = std::str::from_utf8(raw) else {
                incomplete
                    .get_or_insert_with(|| "Workspace has a path that is not UTF-8".to_owned());
                continue;
            };
            if protected(path) || self.root.join(path).starts_with(&self.directory) {
                continue;
            }
            let policy_path = self.policy_path(path)?;
            // Policy-protected paths and paths a permission rule denies are
            // skipped before any filesystem access, so capture never reads
            // content the session is not allowed to touch.
            if self.denied(&policy_path) {
                excluded.insert(policy_path, "excluded".to_owned());
                continue;
            }
            if let Some(fingerprint) = self.omission(path)? {
                omitted.insert(path.to_owned(), fingerprint);
                continue;
            }
            let file = match self.read(path) {
                Ok(Some(file)) => file,
                Ok(None) => continue,
                Err(error) => {
                    incomplete.get_or_insert_with(|| format!("{error:#}"));
                    continue;
                }
            };
            total = total.saturating_add(file.1.len() as u64);
            if total > MAX_SNAPSHOT_BYTES {
                incomplete
                    .get_or_insert_with(|| "Workspace exceeds the snapshot size limit".to_owned());
                break;
            }
            let (version, bytes) = file;
            self.store_blob(&version.oid, &bytes)?;
            if version.permissions != default_permissions(version.mode()) {
                permissions.insert(path.to_owned(), version.permissions);
            }
            write!(
                &mut index_entries,
                "{} {}\t{path}\0",
                version.mode(),
                version.oid
            )?;
        }
        let scratch = tempdir_in(&self.directory)?;
        let index = scratch.path().join("index");
        let mut command = self.snapshot_git();
        command
            .env("GIT_INDEX_FILE", &index)
            .args(["update-index", "-z", "--index-info"]);
        input(command, &index_entries, "build snapshot index")?;
        let tree = output_line(checked(
            self.snapshot_git()
                .env("GIT_INDEX_FILE", &index)
                .arg("write-tree")
                .output()?,
            "write snapshot tree",
        )?)?;
        let reference = format!("refs/vanora/snapshots/{tree}");
        self.update_ref(&reference, Some(&tree))?;
        // Retention orders snapshots by reference mtime, so an existing tree
        // captured again has to look recent.
        OpenOptions::new()
            .write(true)
            .open(self.repo().join(&reference))?
            .set_modified(SystemTime::now())?;
        if !self.limit_snapshots(&tree)? {
            incomplete.get_or_insert_with(|| "The workspace snapshot store is full".to_owned());
        }
        Ok(Capture {
            tree,
            position,
            incomplete,
            omitted,
            excluded,
            permissions,
        })
    }

    // A restore can both disclose and replace file contents. Respect the
    // host's denials as well as the session's current file tool rules.
    fn denied(&self, path: &str) -> bool {
        let input = serde_json::json!({"path":path});
        self.denials.check_write(&self.scope.join(path)).is_err()
            || ["read", "edit", "write"].iter().any(|tool| {
                self.rules
                    .deny_match(&PermissionCall::new(tool, &input))
                    .is_some()
            })
    }

    fn update_ref(&self, reference: &str, oid: Option<&str>) -> Result<()> {
        let mut command = self.snapshot_git();
        command.arg("update-ref");
        if let Some(oid) = oid {
            command.args([reference, oid]);
        } else {
            command.args(["-d", reference]);
        }
        checked(command.output()?, "update snapshot reference")?;
        Ok(())
    }

    fn object_store_kib(&self) -> Result<u64> {
        let output = checked(
            self.snapshot_git().args(["count-objects", "-v"]).output()?,
            "measure snapshot storage",
        )?;
        Ok(String::from_utf8(output)?
            .lines()
            .filter_map(|line| line.split_once(": "))
            .filter(|(name, _)| matches!(*name, "size" | "size-pack"))
            .filter_map(|(_, size)| size.parse::<u64>().ok())
            .sum())
    }

    fn limit_snapshots(&self, current: &str) -> Result<bool> {
        self.limit_snapshots_with_budget(
            current,
            MAX_STORE_KIB,
            MAX_RETAINED_SNAPSHOTS,
            MAX_SNAPSHOT_AGE,
        )
    }

    fn limit_snapshots_with_budget(
        &self,
        current: &str,
        max_store_kib: u64,
        max_retained: usize,
        max_age: Duration,
    ) -> Result<bool> {
        let references = self.repo().join("refs/vanora/snapshots");
        let now = SystemTime::now();
        let mut older = Vec::new();
        for entry in fs::read_dir(references)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name
                .to_str()
                .filter(|name| valid_oid(name) && *name != current)
            else {
                continue;
            };
            let modified = entry.metadata()?.modified()?;
            older.push((modified, name.to_owned()));
        }
        older.sort_unstable_by(|a, b| b.cmp(a));
        let mut retained = Vec::new();
        let mut removed_any = false;
        for (index, (time, oid)) in older.into_iter().enumerate() {
            let over_count = index + 1 >= max_retained;
            let expired = now.duration_since(time).is_ok_and(|age| age > max_age);
            if over_count || expired {
                self.update_ref(&format!("refs/vanora/snapshots/{oid}"), None)?;
                removed_any = true;
            } else {
                retained.push(oid);
            }
        }
        if removed_any {
            self.prune_snapshots()?;
        }
        // Evict the oldest surviving snapshots incrementally until storage
        // returns within budget, preserving newer snapshots instead of wiping
        // the entire history on a small budget overrun.
        let mut store_kib = self.object_store_kib()?;
        while store_kib > max_store_kib {
            let Some(oldest) = retained.pop() else {
                break;
            };
            self.update_ref(&format!("refs/vanora/snapshots/{oldest}"), None)?;
            self.prune_snapshots()?;
            store_kib = self.object_store_kib()?;
        }
        Ok(store_kib <= max_store_kib)
    }

    fn prune_snapshots(&self) -> Result<()> {
        checked(
            self.snapshot_git()
                .args(["prune", "--expire=now"])
                .output()?,
            "prune workspace snapshots",
        )?;
        Ok(())
    }

    /// The files a capture holds, keyed by workspace-relative path.
    pub(crate) fn files(&self, capture: &Capture) -> Result<BTreeMap<String, FileVersion>> {
        ensure!(valid_oid(&capture.tree), "invalid workspace snapshot");
        let output = checked(
            self.snapshot_git()
                .args(["ls-tree", "-r", "-z", &capture.tree])
                .output()?,
            "read workspace snapshot",
        )?;
        let mut files = BTreeMap::new();
        for entry in nul_records(&output) {
            let (header, path) = tree_record(entry)?;
            let fields: Vec<_> = header.split(' ').collect();
            ensure!(
                fields.len() == 3 && fields[1] == "blob" && valid_oid(fields[2]),
                "invalid snapshot file"
            );
            self.path(path)?;
            files.insert(
                path.to_owned(),
                FileVersion {
                    oid: fields[2].to_owned(),
                    permissions: capture
                        .permissions
                        .get(path)
                        .copied()
                        .unwrap_or_else(|| default_permissions(fields[0])),
                },
            );
        }
        Ok(files)
    }

    /// The workspace-relative path permission rules use for `path`.
    pub(crate) fn policy_path(&self, path: &str) -> Result<String> {
        Ok(self
            .path(path)?
            .strip_prefix(&self.scope)?
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/"))
    }

    fn path(&self, path: &str) -> Result<PathBuf> {
        let relative = Path::new(path);
        ensure!(
            !path.is_empty()
                && !protected(path)
                && relative
                    .components()
                    .all(|component| matches!(component, Component::Normal(_))),
            "unsafe workspace path {path}"
        );
        let absolute = self.root.join(relative);
        ensure!(
            absolute.starts_with(&self.scope),
            "{path} is outside the tool workspace"
        );
        Ok(absolute)
    }

    // Inspect every ancestor so a replaced directory cannot redirect a capture
    // or a restore.
    fn parents(&self, path: &Path, create: bool) -> Result<()> {
        let parent = path.parent().context("workspace file has no parent")?;
        let relative = parent.strip_prefix(&self.root)?;
        let mut current = self.root.clone();
        for component in relative.components() {
            current.push(component.as_os_str());
            match fs::symlink_metadata(&current) {
                Ok(metadata) => ensure!(
                    metadata.is_dir() && !metadata.file_type().is_symlink(),
                    "workspace parent is not a regular directory: {}",
                    current.display()
                ),
                Err(error) if error.kind() == ErrorKind::NotFound && create => {
                    fs::create_dir(&current)?
                }
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    /// Why `relative` cannot be stored as a regular blob, if it cannot.
    ///
    /// The fingerprint records what was skipped, so a later capture can report
    /// that the skipped state changed even though no content was read.
    fn omission(&self, relative: &str) -> Result<Option<String>> {
        let path = self.path(relative)?;
        self.parents(&path, false)?;
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        // A symbolic link can point outside the workspace, so only the link
        // target is fingerprinted and never the file it names.
        if metadata.file_type().is_symlink() {
            let target = fs::read_link(&path)?;
            return Ok(Some(format!(
                "link {}",
                blob_oid(target.as_os_str().as_encoded_bytes())
            )));
        }
        // A hard-linked file can be rewritten through another name, so its
        // content would no longer match the snapshot the next capture takes.
        if metadata.is_file() && (metadata.len() > MAX_FILE_BYTES || has_multiple_links(&metadata))
        {
            return Ok(Some(format!(
                "excluded {} {:?}",
                metadata.len(),
                metadata.modified()?
            )));
        }
        if !metadata.is_file() && !metadata.is_dir() {
            // Special files such as Unix domain sockets or FIFOs cannot be
            // stored as Git blobs; track them as omitted instead of marking the
            // whole snapshot incomplete.
            return Ok(Some(special_file_fingerprint(&metadata)));
        }
        Ok(None)
    }

    fn read(&self, relative: &str) -> Result<Option<(FileVersion, Vec<u8>)>> {
        let path = self.path(relative)?;
        self.parents(&path, false)?;
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).with_context(|| format!("inspect {relative}")),
        };
        ensure!(metadata.is_file(), "Unsupported workspace path {relative}");
        ensure!(
            metadata.len() <= MAX_FILE_BYTES,
            "{relative} exceeds the snapshot file size limit"
        );
        // Opening without following links and without blocking keeps a path
        // swapped for a symlink or FIFO between inspection and open harmless.
        #[cfg(unix)]
        let file = File::from(
            rustix::fs::open(
                &path,
                rustix::fs::OFlags::RDONLY
                    | rustix::fs::OFlags::NOFOLLOW
                    | rustix::fs::OFlags::NONBLOCK
                    | rustix::fs::OFlags::CLOEXEC,
                rustix::fs::Mode::empty(),
            )
            .with_context(|| format!("read {relative}"))?,
        );
        #[cfg(not(unix))]
        let file = File::open(&path).with_context(|| format!("read {relative}"))?;
        // Re-check the opened file: the path may have been retargeted since
        // `symlink_metadata`, and the read must stay bounded.
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file() && !has_multiple_links(&metadata),
            "Unsupported workspace path {relative}"
        );
        ensure!(
            metadata.len() <= MAX_FILE_BYTES,
            "{relative} exceeds the snapshot file size limit"
        );
        let mut bytes = Vec::new();
        file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX_FILE_BYTES,
            "{relative} exceeds the snapshot file size limit"
        );
        Ok(Some((
            FileVersion {
                oid: blob_oid(&bytes),
                permissions: file_permissions(&metadata),
            },
            bytes,
        )))
    }

    /// The current on-disk version of `path`, in the same form `files` returns.
    pub(crate) fn current(&self, path: &str) -> Result<Option<FileVersion>> {
        ensure!(
            !self.denied(&self.policy_path(path)?),
            "Access denied for {path}"
        );
        Ok(self.read(path)?.map(|(version, _)| version))
    }

    fn store_blob(&self, oid: &str, bytes: &[u8]) -> Result<()> {
        if self
            .repo()
            .join("objects")
            .join(&oid[..2])
            .join(&oid[2..])
            .is_file()
        {
            return Ok(());
        }
        let mut command = self.snapshot_git();
        command.args(["hash-object", "-w", "--stdin", "--no-filters"]);
        ensure!(
            output_line(input(command, bytes, "store snapshot file")?)? == oid,
            "Git snapshot hash did not match file contents"
        );
        Ok(())
    }

    /// A bounded, non-colorized preview of the change between two versions.
    pub(crate) fn diff(
        &self,
        before: Option<&FileVersion>,
        after: Option<&FileVersion>,
    ) -> Result<String> {
        self.ensure_repo()?;
        let empty = blob_oid(&[]);
        self.store_blob(&empty, &[])?;
        let before = before.map_or(empty.as_str(), |file| file.oid.as_str());
        let after = after.map_or(empty.as_str(), |file| file.oid.as_str());
        ensure!(
            valid_oid(before) && valid_oid(after),
            "invalid snapshot blob"
        );
        let output = self
            .snapshot_git()
            .args([
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                before,
                after,
            ])
            .output()?;
        let bytes = checked(output, "preview workspace diff")?;
        let mut patch =
            String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_PREVIEW_BYTES)]).into_owned();
        if bytes.len() > MAX_PREVIEW_BYTES {
            patch.push_str("\n…");
        }
        Ok(patch)
    }

    /// Replace the on-disk state of `relative` with `target`.
    ///
    /// The restore refuses to run when the file no longer matches `expected`,
    /// and it verifies the stored blob before writing it, so a concurrent edit
    /// or a damaged store cannot silently overwrite workspace content.
    pub(crate) fn restore(
        &self,
        relative: &str,
        expected: Option<&FileVersion>,
        target: Option<&FileVersion>,
    ) -> Result<()> {
        ensure!(
            self.current(relative)?.as_ref() == expected,
            "{relative} changed before restore"
        );
        let path = self.path(relative)?;
        if target == expected {
            return Ok(());
        }
        if let Some(version) = target {
            ensure!(valid_oid(&version.oid), "invalid snapshot blob");
            let bytes = checked(
                self.snapshot_git()
                    .args(["cat-file", "blob", &version.oid])
                    .output()?,
                "read file from snapshot",
            )?;
            ensure!(
                blob_oid(&bytes) == version.oid,
                "snapshot file failed verification"
            );
            self.parents(&path, true)?;
            let mut temp =
                NamedTempFile::new_in(path.parent().context("workspace file has no parent")?)?;
            temp.write_all(&bytes)?;
            set_permissions(temp.as_file(), version)?;
            temp.as_file().sync_all()?;
            let mut retry = Retry::default();
            loop {
                // The program that has the file open may be changing it, so compare again
                // before each attempt.
                ensure!(
                    self.current(relative)?.as_ref() == expected,
                    "{relative} changed before restore"
                );
                match temp.persist(&path) {
                    Ok(_) => break,
                    Err(error) if retry.after(&path, &error.error) => temp = error.file,
                    Err(error) => return Err(error.into()),
                }
            }
        } else {
            fs::remove_file(&path)?;
        }
        sync_directory(path.parent().context("workspace file has no parent")?)?;
        Ok(())
    }
}

pub(crate) fn create_private_dir(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)?;
    Ok(())
}

pub(crate) fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Paths no checkpoint may store, whichever caller asks for them.
fn protected(path: &str) -> bool {
    is_protected_path(Path::new(path))
        || Path::new(path).components().any(|component| {
            component.as_os_str().to_str().is_some_and(|part| {
                part.eq_ignore_ascii_case(".git") || part.eq_ignore_ascii_case(".vanora")
            })
        })
}

fn blob_oid(bytes: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(format!("blob {}\0", bytes.len()));
    hash.update(bytes);
    hex(&hash.finalize())
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut output, "{byte:02x}").expect("write to String");
    }
    output
}

fn valid_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn default_permissions(git_mode: &str) -> u32 {
    if git_mode == "100755" { 0o755 } else { 0o644 }
}

fn file_permissions(metadata: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        std::os::unix::fs::PermissionsExt::mode(&metadata.permissions()) & 0o777
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        0o644
    }
}

fn has_multiple_links(metadata: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::MetadataExt::nlink(metadata) > 1
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        false
    }
}

fn set_permissions(file: &File, version: &FileVersion) -> Result<()> {
    #[cfg(unix)]
    file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(
        version.permissions & 0o777,
    ))?;
    #[cfg(not(unix))]
    let _ = (file, version);
    Ok(())
}

/// Git with every inherited configuration source removed.
///
/// The environment is cleared of `GIT_*` variables so a caller or a hook
/// cannot redirect the store, and optional locks stay off so inspection never
/// writes to the project repository.
fn git() -> Command {
    let mut command = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.as_os_str().to_string_lossy().starts_with("GIT_") {
            command.env_remove(name);
        }
    }
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_LITERAL_PATHSPECS", "1");
    command
}

fn source(directory: &Path) -> Command {
    let mut command = git();
    command
        .env_remove("GIT_CONFIG_GLOBAL")
        .current_dir(directory)
        .args(["-c", "core.fsmonitor=false"]);
    command
}

fn input(mut command: Command, bytes: &[u8], action: &str) -> Result<Vec<u8>> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let written = child
        .stdin
        .take()
        .context("Git process has no stdin")?
        .write_all(bytes);
    let result = checked(child.wait_with_output()?, action)?;
    written?;
    Ok(result)
}

fn checked(output: Output, action: &str) -> Result<Vec<u8>> {
    if !output.status.success() {
        bail!(
            "{action}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

fn optional_line(output: Output) -> Result<Option<String>> {
    if output.status.code() == Some(1) {
        return Ok(None);
    }
    output_line(checked(output, "inspect Git position")?).map(Some)
}

fn output_line(bytes: Vec<u8>) -> Result<String> {
    let output = String::from_utf8(bytes)?;
    Ok(output.strip_suffix('\n').unwrap_or(&output).to_owned())
}

fn nul_records(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
}

fn special_file_fingerprint(metadata: &fs::Metadata) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let file_type = metadata.file_type();
        let kind = if file_type.is_socket() {
            "socket"
        } else if file_type.is_fifo() {
            "fifo"
        } else if file_type.is_block_device() {
            "block"
        } else if file_type.is_char_device() {
            "char"
        } else {
            "special"
        };
        format!("special {kind} {:o} {}", metadata.mode(), metadata.ino())
    }
    #[cfg(not(unix))]
    {
        format!("special {:?}", metadata.modified().ok())
    }
}

fn tree_record(entry: &[u8]) -> Result<(&str, &str)> {
    std::str::from_utf8(entry)?
        .split_once('\t')
        .context("invalid Git path record")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_git_workspace() -> Result<(tempfile::TempDir, tempfile::TempDir, WorkspaceSnapshots)> {
        let repo = tempfile::tempdir()?;
        let storage = tempfile::tempdir()?;
        checked(
            Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(repo.path())
                .output()?,
            "init test repo",
        )?;
        fs::write(repo.path().join("tracked.txt"), "initial\n")?;
        checked(
            Command::new("git")
                .args(["add", "tracked.txt"])
                .current_dir(repo.path())
                .output()?,
            "add tracked file",
        )?;
        let workspace = WorkspaceSnapshots::discover(repo.path().to_path_buf(), storage.path())?
            .context("workspace snapshots")?;
        Ok((repo, storage, workspace))
    }

    #[cfg(unix)]
    #[test]
    fn untracked_unix_socket_is_omitted_without_marking_snapshot_incomplete() -> Result<()> {
        let (repo, _storage, workspace) = init_git_workspace()?;
        let _untracked_listener =
            std::os::unix::net::UnixListener::bind(repo.path().join("dev.sock"))?;
        assert!(
            workspace
                .omission("dev.sock")?
                .is_some_and(|fingerprint| fingerprint.starts_with("special socket ")),
            "untracked socket must be classified as omitted"
        );

        // Also verify capture() end-to-end when Git enumerates a socket path
        // (older Git versions include untracked sockets in ls-files --others,
        // and every Git version includes cached paths replaced by sockets).
        let tracked_sock = repo.path().join("tracked.sock");
        fs::write(&tracked_sock, "placeholder\n")?;
        checked(
            Command::new("git")
                .args(["add", "tracked.sock"])
                .current_dir(repo.path())
                .output()?,
            "stage tracked socket path",
        )?;
        fs::remove_file(&tracked_sock)?;
        let _tracked_listener = std::os::unix::net::UnixListener::bind(&tracked_sock)?;

        let capture = workspace.capture()?;
        assert!(
            capture.incomplete.is_none(),
            "socket should not make snapshot incomplete: {:?}",
            capture.incomplete
        );
        assert!(
            capture
                .omitted
                .get("tracked.sock")
                .is_some_and(|fingerprint| fingerprint.starts_with("special socket ")),
            "expected omitted socket entry, got {:?}",
            capture.omitted
        );
        Ok(())
    }

    #[test]
    fn denied_paths_are_excluded_at_capture() -> Result<()> {
        let (repo, _storage, workspace) = init_git_workspace()?;
        fs::write(repo.path().join("secret.txt"), "hidden\n")?;
        let rules = PermissionRules::from_json(r#"{"deny": ["Read(secret.txt)"]}"#)?;
        let capture = workspace.clone().with_rules(rules.clone()).capture()?;
        assert!(
            capture.excluded.contains_key("secret.txt"),
            "denial must exclude the path: {:?}",
            capture.excluded
        );
        assert!(!workspace.files(&capture)?.contains_key("secret.txt"));
        assert!(
            workspace.capture()?.excluded.is_empty(),
            "without rules the path is capturable"
        );
        assert!(
            workspace
                .with_rules(rules)
                .capture()?
                .changed_exclusion(&capture)
                .is_none(),
            "stable exclusion is not a change"
        );
        Ok(())
    }

    #[test]
    fn limit_snapshots_evicts_oldest_incrementally_until_within_budget() -> Result<()> {
        let (repo, _storage, workspace) = init_git_workspace()?;
        let mut captures = Vec::new();
        let mut pseudo = 0x1234_5678_9abc_def0_u64;
        for index in 0..4 {
            // Write distinct incompressible data so each snapshot adds loose-object KiB.
            let mut blob = Vec::with_capacity(64 * 1024);
            for _ in 0..(64 * 1024 / 8) {
                pseudo = pseudo
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1 + index);
                blob.extend_from_slice(&pseudo.to_le_bytes());
            }
            fs::write(repo.path().join("payload.bin"), &blob)?;
            let capture = workspace.capture()?;
            // Space out reference modification times so ordering is deterministic.
            let ref_path = workspace
                .repo()
                .join(format!("refs/vanora/snapshots/{}", capture.tree));
            let mtime = SystemTime::now() - Duration::from_secs((10 - index) * 60);
            OpenOptions::new()
                .write(true)
                .open(&ref_path)?
                .set_modified(mtime)?;
            captures.push(capture);
        }

        let total_kib = workspace.object_store_kib()?;
        let current = &captures[3].tree;
        // Pick a budget strictly smaller than all 4 snapshots, but large enough
        // for 3 snapshots after evicting only the oldest one.
        let budget = total_kib.saturating_sub(32);
        assert!(workspace.limit_snapshots_with_budget(
            current,
            budget,
            MAX_RETAINED_SNAPSHOTS,
            MAX_SNAPSHOT_AGE
        )?);

        let ref_exists = |tree: &str| {
            workspace
                .repo()
                .join(format!("refs/vanora/snapshots/{tree}"))
                .exists()
        };
        assert!(
            !ref_exists(&captures[0].tree),
            "oldest snapshot should be evicted"
        );
        assert!(
            ref_exists(&captures[1].tree) || ref_exists(&captures[2].tree),
            "incremental eviction must retain newer older snapshots once within budget"
        );
        assert!(
            ref_exists(&captures[2].tree),
            "second newest snapshot should remain"
        );
        assert!(
            ref_exists(&captures[3].tree),
            "current snapshot must remain"
        );
        Ok(())
    }
}
