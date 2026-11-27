//! Worktree snapshots in a private Git object store.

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

const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_SNAPSHOT_BYTES: u64 = 512 * 1024 * 1024;
const MAX_SNAPSHOT_PATHS: usize = 100_000;
const MAX_PREVIEW_BYTES: usize = 8 * 1024;
const MAX_RETAINED_SNAPSHOTS: usize = 256;
const MAX_STORE_KIB: u64 = 2 * 1024 * 1024;
const MAX_SNAPSHOT_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[derive(Clone, Debug)]
pub(crate) struct WorkspaceSnapshots {
    root: PathBuf,
    scope: PathBuf,
    directory: PathBuf,
    pub(crate) key: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Capture {
    tree: String,
    pub(crate) position: GitPosition,
    pub(crate) incomplete: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    omitted: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    permissions: BTreeMap<String, u32>,
}

impl Capture {
    pub(crate) fn same_files(&self, other: &Self) -> bool {
        self.tree == other.tree && self.permissions == other.permissions
    }

    pub(crate) fn changed_omission(&self, other: &Self) -> Option<String> {
        self.omitted
            .keys()
            .chain(other.omitted.keys())
            .find(|path| self.omitted.get(*path) != other.omitted.get(*path))
            .map(|path| format!("Unsupported workspace path changed: {path}"))
    }
}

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

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GitPosition {
    pub(crate) head: Option<String>,
    pub(crate) branch: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GitPath {
    pub(crate) head: Option<String>,
    pub(crate) index: Option<String>,
    pub(crate) unmerged: bool,
}

impl WorkspaceSnapshots {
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
        let mut hash = Sha256::new();
        hash.update(root.as_os_str().as_encoded_bytes());
        let directory = storage.join("worktrees").join(hex(&hash.finalize()));
        Ok(Some(Self {
            root,
            scope,
            directory,
            key,
        }))
    }

    #[cfg(test)]
    pub(crate) fn lock(&self) -> Result<File> {
        let lock = self.open_lock()?;
        fs2::FileExt::lock_exclusive(&lock).context("lock workspace snapshots")?;
        Ok(lock)
    }

    pub(crate) fn try_lock(&self) -> Result<Option<File>> {
        let lock = self.open_lock()?;
        match fs2::FileExt::try_lock_exclusive(&lock) {
            Ok(()) => Ok(Some(lock)),
            Err(error) if error.kind() == ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error).context("lock workspace snapshots"),
        }
    }

    fn open_lock(&self) -> Result<File> {
        create_private_dir(&self.directory)?;
        Ok(OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.directory.join("workspace.lock"))?)
    }

    pub(crate) fn journal(&self) -> PathBuf {
        self.directory.join("restore.json")
    }

    fn repo(&self) -> PathBuf {
        self.directory.join("objects.git")
    }

    fn ensure_repo(&self) -> Result<()> {
        let repo = self.repo();
        if !repo.join("HEAD").exists() {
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
            if submodules.contains(raw) {
                continue;
            }
            let Ok(path) = std::str::from_utf8(raw) else {
                incomplete
                    .get_or_insert_with(|| "Workspace has a path that is not UTF-8".to_owned());
                continue;
            };
            if protected(path) {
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
            permissions,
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
        let over_budget = self.object_store_kib()? > MAX_STORE_KIB;
        let remove = older
            .iter()
            .enumerate()
            .filter_map(|(index, (time, oid))| {
                ((over_budget && index > 0)
                    || index + 1 >= MAX_RETAINED_SNAPSHOTS
                    || now
                        .duration_since(*time)
                        .is_ok_and(|age| age > MAX_SNAPSHOT_AGE))
                .then_some(oid)
            })
            .collect::<Vec<_>>();
        if !remove.is_empty() || over_budget {
            for oid in remove {
                self.update_ref(&format!("refs/vanora/snapshots/{oid}"), None)?;
            }
            checked(
                self.snapshot_git()
                    .args(["prune", "--expire=now"])
                    .output()?,
                "prune workspace snapshots",
            )?;
        }
        Ok(!over_budget || self.object_store_kib()? <= MAX_STORE_KIB)
    }

    pub(crate) fn pin_revert<'a>(
        &self,
        session: crate::SessionId,
        operation: uuid::Uuid,
        original: &Capture,
        versions: impl Iterator<Item = &'a FileVersion>,
    ) -> Result<()> {
        let mut contents = Vec::new();
        write!(&mut contents, "040000 tree {}\toriginal\0", original.tree)?;
        for oid in versions.map(|file| &file.oid).collect::<BTreeSet<_>>() {
            ensure!(valid_oid(oid), "invalid revert blob");
            write!(&mut contents, "100644 blob {oid}\t{oid}\0")?;
        }
        let mut command = self.snapshot_git();
        command.args(["mktree", "-z"]);
        let tree = output_line(input(command, &contents, "protect pending redo contents")?)?;
        self.update_ref(
            &format!("refs/vanora/reverts/{session}/{operation}"),
            Some(&tree),
        )
    }

    pub(crate) fn remove_revert_pins(
        &self,
        session: crate::SessionId,
        keep: Option<uuid::Uuid>,
    ) -> Result<()> {
        let directory = self.repo().join(format!("refs/vanora/reverts/{session}"));
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let entry = entry?;
            if let Some(operation) = entry
                .file_name()
                .to_str()
                .and_then(|name| uuid::Uuid::parse_str(name).ok())
                && Some(operation) != keep
            {
                self.remove_revert_pin(session, operation)?;
            }
        }
        Ok(())
    }

    pub(crate) fn remove_revert_pin(
        &self,
        session: crate::SessionId,
        operation: uuid::Uuid,
    ) -> Result<()> {
        self.update_ref(&format!("refs/vanora/reverts/{session}/{operation}"), None)
    }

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

    // Inspect every ancestor so a replaced directory cannot redirect a restore.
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

    fn omission(&self, relative: &str) -> Result<Option<String>> {
        let path = self.path(relative)?;
        self.parents(&path, false)?;
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if metadata.file_type().is_symlink() {
            let target = fs::read_link(&path)?;
            return Ok(Some(format!(
                "link {}",
                blob_oid(target.as_os_str().as_encoded_bytes())
            )));
        }
        if metadata.is_file() && (metadata.len() > MAX_FILE_BYTES || has_multiple_links(&metadata))
        {
            return Ok(Some(format!(
                "excluded {} {:?}",
                metadata.len(),
                metadata.modified()?
            )));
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
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file() && !has_multiple_links(&metadata),
            "Unsupported workspace path {relative}"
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

    pub(crate) fn current(&self, path: &str) -> Result<Option<FileVersion>> {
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
            ensure!(
                self.current(relative)?.as_ref() == expected,
                "{relative} changed before restore"
            );
            temp.persist(&path)?;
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

fn protected(path: &str) -> bool {
    crate::permissions::is_protected_path(Path::new(path))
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

fn tree_record(entry: &[u8]) -> Result<(&str, &str)> {
    std::str::from_utf8(entry)?
        .split_once('\t')
        .context("invalid Git path record")
}
