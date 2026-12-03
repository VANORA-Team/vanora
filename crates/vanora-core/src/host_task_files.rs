//! Content verification and isolated local files for delegated work.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fmt::{self, Write as _},
    fs::{self, File, Metadata},
    io::{Read, Seek, Write},
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
use vanora_protocol::host_task::{HostTaskFile, HostTaskFileChange, HostTaskVersion};

pub const MAX_REVIEW_CONTENT_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_REVIEW_FILES: usize = 10_000;
const VANORA_DIRECTORY: &str = ".vanora";
const PERMISSIONS_FILE: &str = "permissions.json";

/// Files in the task's verified local starting state.
#[derive(Debug)]
pub struct Baseline {
    files: BTreeMap<String, HostTaskFile>,
}

#[derive(Debug)]
pub struct ReviewChanges {
    pub files: Vec<HostTaskFileChange>,
    pub omitted_entries: usize,
}

#[derive(Debug)]
struct UnsupportedEntry;

impl fmt::Display for UnsupportedEntry {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .write_str("task trees cannot contain symbolic links, reparse points or special files")
    }
}

impl std::error::Error for UnsupportedEntry {}

/// Compute the identity of the current files without storing their contents.
pub fn inspect(root: &Path) -> Result<HostTaskVersion> {
    let root = Directory::open(root)?;
    let mut version = TreeVersion::new();
    walk(&root, "", None, None, &|| false, &mut |path, file| {
        version.record(&path, file.as_ref().map(|(identity, _)| identity))
    })?;
    Ok(version.finish())
}

/// Copy a Host's own files to an empty task directory and verify the copy.
pub fn prepare(root: &Path, destination: &Path, expected: &HostTaskVersion) -> Result<Baseline> {
    prepare_with_cancel(root, destination, expected, || false)
}

#[cfg(target_os = "linux")]
pub(crate) fn open_task_directory(path: &Path) -> Result<File> {
    Ok(Directory::open(path)?.handle)
}

/// Prepare a local task copy, checking for cancellation during filesystem work.
pub fn prepare_with_cancel(
    root: &Path,
    destination: &Path,
    expected: &HostTaskVersion,
    is_cancelled: impl Fn() -> bool,
) -> Result<Baseline> {
    check_cancelled(&is_cancelled)?;
    let root = Directory::open(root)?;
    let destination = Directory::open(destination)?;
    ensure!(
        !root.path.starts_with(&destination.path),
        "the task directory contains the original workspace"
    );
    if let Ok(relative) = destination.path.strip_prefix(&root.path) {
        ensure!(
            matches!(relative.components().next(), Some(Component::Normal(name)) if excluded(name)),
            "the task directory is inside the verified files"
        );
    }
    ensure!(
        destination.names(&is_cancelled)?.is_empty(),
        "the task directory must be empty"
    );
    // The destination is opened a second time for verification. The identity
    // recorded for the run describes what it will actually read.
    walk(
        &root,
        "",
        Some(&destination),
        None,
        &is_cancelled,
        &mut |_, _| Ok(()),
    )?;
    let destination = Directory::open(&destination.path)?;
    let mut version = TreeVersion::new();
    let mut files = BTreeMap::new();
    walk(
        &destination,
        "",
        None,
        None,
        &is_cancelled,
        &mut |path, file| {
            version.record(&path, file.as_ref().map(|(identity, _)| identity))?;
            if let Some((identity, _)) = file {
                files.insert(path, identity);
            }
            Ok(())
        },
    )?;
    check_cancelled(&is_cancelled)?;
    let actual = version.finish();
    ensure!(
        &actual == expected,
        "the selected workspace does not contain the approved version (expected {}, found {})",
        expected.sha256,
        actual.sha256
    );
    Ok(Baseline { files })
}

/// Collect file-level changes, including reviewable content up to the budget.
pub fn changes(root: &Path, baseline: &Baseline) -> Result<ReviewChanges> {
    let root = Directory::open(root)?;
    let mut removed = baseline.files.clone();
    let mut result = Vec::new();
    let mut omitted = BTreeSet::new();
    let mut remaining = MAX_REVIEW_CONTENT_BYTES;
    walk(
        &root,
        "",
        None,
        Some(&mut omitted),
        &|| false,
        &mut |path, entry| {
            let Some((after, mut file)) = entry else {
                return Ok(());
            };
            let before = removed.remove(&path);
            if before.as_ref() == Some(&after) {
                return Ok(());
            }
            ensure!(
                result.len() < MAX_REVIEW_FILES,
                "too many changed task files"
            );
            let content_base64 = if after.bytes <= remaining as u64 {
                file.rewind()?;
                let mut content = Vec::with_capacity(after.bytes as usize);
                file.take(after.bytes + 1).read_to_end(&mut content)?;
                ensure!(
                    content.len() as u64 == after.bytes && digest(&content) == after.sha256,
                    "task file {path} changed during review collection"
                );
                remaining -= content.len();
                Some(STANDARD.encode(content))
            } else {
                None
            };
            result.push(HostTaskFileChange {
                path,
                before,
                after: Some(after),
                content_base64,
            });
            Ok(())
        },
    )?;
    // When an output replaces a directory with a link, its previous files
    // were not inspected. Do not report them as ordinary removals.
    removed.retain(|path, _| {
        !Path::new(path)
            .ancestors()
            .any(|ancestor| ancestor.to_str().is_some_and(|name| omitted.contains(name)))
    });
    ensure!(
        result.len() + removed.len() <= MAX_REVIEW_FILES,
        "too many changed task files"
    );
    result.extend(
        removed
            .into_iter()
            .map(|(path, before)| HostTaskFileChange {
                path,
                before: Some(before),
                after: None,
                content_base64: None,
            }),
    );
    result.sort_unstable_by(|left, right| left.path.cmp(&right.path));
    Ok(ReviewChanges {
        files: result,
        omitted_entries: omitted.len(),
    })
}

pub fn digest(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn hex(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(output, "{byte:02x}").expect("write to String");
    }
    output
}

struct TreeVersion {
    hash: Sha256,
    files: u64,
    bytes: u64,
}

impl TreeVersion {
    fn new() -> Self {
        Self {
            hash: Sha256::new_with_prefix(b"vanora-host-task-files-v1\0"),
            files: 0,
            bytes: 0,
        }
    }

    fn record(&mut self, path: &str, identity: Option<&HostTaskFile>) -> Result<()> {
        self.hash.update((path.len() as u64).to_be_bytes());
        self.hash.update(path);
        if let Some(identity) = identity {
            self.hash.update(b"f");
            self.hash.update(identity.bytes.to_be_bytes());
            self.hash.update(identity.sha256.as_bytes());
            self.files = self.files.checked_add(1).context("too many task files")?;
            self.bytes = self
                .bytes
                .checked_add(identity.bytes)
                .context("too many task bytes")?;
        } else {
            self.hash.update(b"d");
        }
        Ok(())
    }

    fn finish(self) -> HostTaskVersion {
        HostTaskVersion {
            sha256: hex(&self.hash.finalize()),
            files: self.files,
            bytes: self.bytes,
        }
    }
}

fn walk(
    directory: &Directory,
    prefix: &str,
    destination: Option<&Directory>,
    mut omitted: Option<&mut BTreeSet<String>>,
    is_cancelled: &dyn Fn() -> bool,
    visit: &mut impl FnMut(String, Option<(HostTaskFile, File)>) -> Result<()>,
) -> Result<()> {
    check_cancelled(is_cancelled)?;
    let mut names = directory
        .names(is_cancelled)?
        .into_iter()
        .filter(|name| name == VANORA_DIRECTORY || !excluded(name))
        .map(|name| {
            let path = directory.path.join(&name);
            let name = name
                .into_string()
                .ok()
                .with_context(|| format!("task path {} is not Unicode", path.display()))?;
            ensure!(
                !name.contains('\\'),
                "task path {} contains a backslash",
                path.display()
            );
            Ok(name)
        })
        .collect::<Result<Vec<_>>>()?;
    names.sort_unstable();
    for name in names {
        check_cancelled(is_cancelled)?;
        let relative = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        if name == VANORA_DIRECTORY {
            if let Err(error) =
                visit_permissions(directory, &relative, destination, is_cancelled, visit)
            {
                omit_unsupported(omitted.as_deref_mut(), relative, error)?;
            }
            continue;
        }
        let child_path = directory.path.join(&name);
        let name = OsStr::new(&name);
        let (mut file, metadata) = match directory
            .open_child(name, &child_path)
            .with_context(|| format!("open task path {}", child_path.display()))
        {
            Ok(opened) => opened,
            Err(error) => {
                omit_unsupported(omitted.as_deref_mut(), relative, error)?;
                continue;
            }
        };
        if metadata.is_dir() {
            let target = destination
                .map(|destination| destination.create_directory(name))
                .transpose()?;
            visit(relative.clone(), None)?;
            let child = Directory::from_opened(child_path, file);
            walk(
                &child,
                &relative,
                target.as_ref(),
                omitted.as_deref_mut(),
                is_cancelled,
                visit,
            )?;
        } else {
            let output = destination
                .map(|destination| destination.create_file(name))
                .transpose()?;
            let identity = scan_file(&mut file, &metadata, output, is_cancelled)
                .with_context(|| format!("read task file {}", child_path.display()))?;
            visit(relative, Some((identity, file)))?;
        }
    }
    Ok(())
}

fn omit_unsupported(
    omitted: Option<&mut BTreeSet<String>>,
    path: String,
    error: anyhow::Error,
) -> Result<()> {
    if let Some(omitted) = omitted
        && error.is::<UnsupportedEntry>()
    {
        omitted.insert(path);
        Ok(())
    } else {
        Err(error)
    }
}

fn visit_permissions(
    directory: &Directory,
    relative: &str,
    destination: Option<&Directory>,
    is_cancelled: &dyn Fn() -> bool,
    visit: &mut impl FnMut(String, Option<(HostTaskFile, File)>) -> Result<()>,
) -> Result<()> {
    let admin_name = OsStr::new(VANORA_DIRECTORY);
    let admin_path = directory.path.join(admin_name);
    let (admin_handle, metadata) = directory
        .open_child(admin_name, &admin_path)
        .with_context(|| format!("open task configuration directory {}", admin_path.display()))?;
    if !metadata.is_dir() {
        return Ok(());
    }
    let admin = Directory::from_opened(admin_path, admin_handle);
    let name = OsStr::new(PERMISSIONS_FILE);
    let path = admin.path.join(name);
    let (mut file, metadata) = match admin.open_child(name, &path) {
        Ok(opened) => opened,
        Err(error) if not_found(&error) => return Ok(()),
        Err(error) => return Err(error).with_context(|| format!("open {}", path.display())),
    };
    if !metadata.is_file() {
        return Err(
            anyhow::Error::new(UnsupportedEntry).context(format!("open {}", path.display()))
        );
    }
    let output = destination
        .map(|destination| destination.create_directory(admin_name)?.create_file(name))
        .transpose()?;
    let identity = scan_file(&mut file, &metadata, output, is_cancelled)?;
    visit(relative.to_owned(), None)?;
    visit(
        format!("{relative}/{PERMISSIONS_FILE}"),
        Some((identity, file)),
    )?;
    Ok(())
}

fn not_found(error: &anyhow::Error) -> bool {
    #[cfg(unix)]
    if error.downcast_ref::<rustix::io::Errno>() == Some(&rustix::io::Errno::NOENT) {
        return true;
    }
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

fn excluded(name: &OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case(VANORA_DIRECTORY)
    })
}

fn scan_file(
    file: &mut File,
    metadata: &Metadata,
    mut output: Option<File>,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<HostTaskFile> {
    let mut hash = Sha256::new();
    let mut bytes = 0_u64;
    let mut buffer = [0; 64 * 1024];
    let mut reader = file.take(metadata.len().saturating_add(1));
    loop {
        check_cancelled(is_cancelled)?;
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        bytes = bytes
            .checked_add(read as u64)
            .context("task file is too large")?;
        let chunk = &buffer[..read];
        hash.update(chunk);
        if let Some(output) = &mut output {
            output.write_all(chunk)?;
        }
    }
    let final_metadata = file.metadata()?;
    ensure!(
        bytes == metadata.len()
            && bytes == final_metadata.len()
            && metadata.modified()? == final_metadata.modified()?,
        "file changed while it was being read"
    );
    if let Some(output) = output {
        #[cfg(unix)]
        let permissions = {
            use std::os::unix::fs::PermissionsExt;
            fs::Permissions::from_mode(metadata.permissions().mode() & 0o777)
        };
        #[cfg(not(unix))]
        let permissions = metadata.permissions();
        output.set_permissions(permissions)?;
    }
    Ok(HostTaskFile {
        sha256: hex(&hash.finalize()),
        bytes,
    })
}

fn check_cancelled(is_cancelled: &dyn Fn() -> bool) -> Result<()> {
    ensure!(!is_cancelled(), "Host task preparation was cancelled");
    Ok(())
}

/// A verified local directory. Child names passed to this API are single
/// components supplied by the directory walk or generated by the caller.
pub(crate) struct Directory {
    pub(crate) path: PathBuf,
    #[cfg(unix)]
    pub(crate) handle: File,
}

impl Directory {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let metadata = fs::symlink_metadata(path)?;
        ensure!(
            metadata.is_dir() && !is_redirect(&metadata),
            "task root must be a real directory"
        );
        let path = dunce::canonicalize(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let flags = rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::NOFOLLOW
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::CLOEXEC;
            let handle = File::from(rustix::fs::open(&path, flags, rustix::fs::Mode::empty())?);
            let opened = handle.metadata()?;
            ensure!(
                opened.dev() == metadata.dev() && opened.ino() == metadata.ino(),
                "task root changed as it was opened"
            );
            Ok(Self { path, handle })
        }
        #[cfg(not(unix))]
        {
            Ok(Self { path })
        }
    }

    #[cfg(unix)]
    pub(crate) fn from_opened(path: PathBuf, handle: File) -> Self {
        Self { path, handle }
    }

    #[cfg(unix)]
    fn names(&self, is_cancelled: &dyn Fn() -> bool) -> Result<Vec<OsString>> {
        use std::os::unix::ffi::OsStrExt;
        let mut names = Vec::new();
        for entry in rustix::fs::Dir::read_from(&self.handle)? {
            check_cancelled(is_cancelled)?;
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if name != b"." && name != b".." {
                names.push(OsStr::from_bytes(name).to_owned());
            }
        }
        Ok(names)
    }

    #[cfg(unix)]
    pub(crate) fn open_child(&self, name: &OsStr, _path: &Path) -> Result<(File, Metadata)> {
        use rustix::fs::{AtFlags, FileType, Mode, OFlags, fstat, openat, statat};

        let stat = statat(&self.handle, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let file_type = FileType::from_raw_mode(stat.st_mode);
        if !matches!(file_type, FileType::Directory | FileType::RegularFile) {
            return Err(UnsupportedEntry.into());
        }
        let mut flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        if file_type == FileType::Directory {
            flags |= OFlags::DIRECTORY;
        }
        let handle = File::from(openat(&self.handle, name, flags, Mode::empty())?);
        let opened = fstat(&handle)?;
        let metadata = handle.metadata()?;
        ensure!(
            opened.st_dev == stat.st_dev
                && opened.st_ino == stat.st_ino
                && (metadata.is_file() || metadata.is_dir()),
            "task path changed as it was opened"
        );
        Ok((handle, metadata))
    }

    #[cfg(unix)]
    pub(crate) fn create_directory(&self, name: &OsStr) -> Result<Self> {
        use rustix::fs::{Mode, mkdirat};

        mkdirat(&self.handle, name, Mode::RUSR | Mode::WUSR | Mode::XUSR)?;
        let path = self.path.join(name);
        let (handle, metadata) = self.open_child(name, &path)?;
        ensure!(metadata.is_dir(), "task directory changed during creation");
        Ok(Self { path, handle })
    }

    #[cfg(unix)]
    pub(crate) fn create_file(&self, name: &OsStr) -> Result<File> {
        use rustix::fs::{Mode, OFlags, openat};

        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
        Ok(File::from(openat(
            &self.handle,
            name,
            flags,
            Mode::RUSR | Mode::WUSR,
        )?))
    }

    #[cfg(not(unix))]
    pub(crate) fn from_opened(path: PathBuf, _handle: File) -> Self {
        Self { path }
    }

    #[cfg(not(unix))]
    fn names(&self, is_cancelled: &dyn Fn() -> bool) -> Result<Vec<OsString>> {
        self.ensure_current_path()?;
        let mut names = Vec::new();
        for entry in fs::read_dir(&self.path)? {
            check_cancelled(is_cancelled)?;
            names.push(entry?.file_name());
        }
        Ok(names)
    }

    #[cfg(not(unix))]
    fn ensure_current_path(&self) -> Result<()> {
        ensure!(
            dunce::canonicalize(&self.path)? == self.path
                && !is_redirect(&fs::symlink_metadata(&self.path)?),
            "task directory resolves outside its original location"
        );
        Ok(())
    }

    #[cfg(not(unix))]
    pub(crate) fn open_child(&self, _name: &OsStr, path: &Path) -> Result<(File, Metadata)> {
        use std::os::windows::fs::OpenOptionsExt;

        // BACKUP_SEMANTICS allows opening directories. OPEN_REPARSE_POINT
        // prevents opening a file through a newly substituted reparse point.
        const BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        let metadata = fs::symlink_metadata(path)?;
        if is_redirect(&metadata) || !(metadata.is_file() || metadata.is_dir()) {
            return Err(UnsupportedEntry.into());
        }
        ensure!(
            dunce::canonicalize(path)? == path,
            "task path was redirected"
        );
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(BACKUP_SEMANTICS | OPEN_REPARSE_POINT)
            .open(path)?;
        let opened = file.metadata()?;
        ensure!(
            !is_redirect(&opened)
                && (opened.is_file() || opened.is_dir())
                && opened.is_dir() == metadata.is_dir()
                && dunce::canonicalize(path)? == path,
            "task path changed as it was opened"
        );
        Ok((file, opened))
    }

    #[cfg(not(unix))]
    pub(crate) fn create_directory(&self, name: &OsStr) -> Result<Self> {
        self.ensure_current_path()?;
        let path = self.path.join(name);
        fs::create_dir(&path)?;
        Self::open(&path)
    }

    #[cfg(not(unix))]
    pub(crate) fn create_file(&self, name: &OsStr) -> Result<File> {
        self.ensure_current_path()?;
        Ok(File::create_new(self.path.join(name))?)
    }
}

fn is_redirect(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(root: &Path) -> Result<()> {
        fs::create_dir_all(root.join("submodule/empty"))?;
        fs::create_dir_all(root.join(".git"))?;
        fs::create_dir_all(root.join(".vanora"))?;
        fs::write(root.join(".git/HEAD"), b"private HEAD")?;
        fs::write(root.join(".vanora/settings.json"), b"private settings")?;
        fs::write(root.join("submodule/.git"), b"gitdir: ../../elsewhere")?;
        fs::write(root.join("submodule/file"), b"dirty submodule bytes")?;
        fs::write(root.join("new file"), b"selected bytes\n")?;
        Ok(())
    }

    #[test]
    fn prepares_exact_local_files_and_preserves_original_when_task_edits() -> Result<()> {
        let a = tempfile::tempdir()?;
        files(a.path())?;
        let approved = inspect(a.path())?;
        assert_eq!(approved.files, 2);

        let b = tempfile::tempdir()?;
        files(b.path())?;
        fs::write(b.path().join(".git/HEAD"), b"other private HEAD")?;
        let task = b.path().join(".vanora/host-tasks/id/workspace");
        fs::create_dir_all(&task)?;
        let baseline = prepare(b.path(), &task, &approved)?;
        assert!(task.join("submodule/empty").is_dir());
        assert!(!task.join("submodule/.git").exists());
        assert!(!task.join(".vanora").exists());

        fs::write(task.join("new file"), b"improved\n")?;
        fs::remove_file(task.join("submodule/file"))?;
        fs::write(task.join("new result"), b"\x00\xff")?;
        assert_eq!(fs::read(b.path().join("new file"))?, b"selected bytes\n");
        assert_eq!(
            fs::read(b.path().join("submodule/file"))?,
            b"dirty submodule bytes"
        );
        assert_eq!(fs::read(b.path().join(".git/HEAD"))?, b"other private HEAD");

        let result = changes(&task, &baseline)?;
        assert_eq!(result.omitted_entries, 0);
        let result = result.files;
        assert_eq!(result.len(), 3);
        assert_eq!(result[0].path, "new file");
        assert_eq!(
            result[0].before.as_ref().unwrap().sha256,
            digest(b"selected bytes\n"),
        );
        assert_eq!(
            result[0].after.as_ref().unwrap().sha256,
            digest(b"improved\n"),
        );
        assert_eq!(
            result[0].content_base64.as_deref(),
            Some(STANDARD.encode(b"improved\n").as_str()),
        );
        assert_eq!(result[1].path, "new result");
        assert!(result[1].before.is_none());
        assert_eq!(result[1].content_base64.as_deref(), Some("AP8="));
        assert_eq!(result[2].path, "submodule/file");
        assert!(result[2].after.is_none());
        assert!(result[2].content_base64.is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn review_keeps_regular_changes_when_task_creates_links() -> Result<()> {
        use std::os::unix::fs::symlink;

        let source = tempfile::tempdir()?;
        files(source.path())?;
        let task = tempfile::tempdir()?;
        let baseline = prepare(source.path(), task.path(), &inspect(source.path())?)?;

        fs::write(task.path().join("new file"), b"edited")?;
        fs::remove_dir_all(task.path().join("submodule"))?;
        symlink(
            source.path().join("submodule"),
            task.path().join("submodule"),
        )?;
        symlink(
            source.path().join("new file"),
            task.path().join("generated-link"),
        )?;

        let review = changes(task.path(), &baseline)?;
        assert_eq!(review.omitted_entries, 2);
        assert_eq!(review.files.len(), 1);
        assert_eq!(review.files[0].path, "new file");
        assert_eq!(
            review.files[0].after.as_ref().unwrap().sha256,
            digest(b"edited")
        );
        Ok(())
    }

    #[test]
    fn rejects_mismatched_content_and_nonempty_copy() -> Result<()> {
        let source = tempfile::tempdir()?;
        let path = source.path().join("content");
        fs::write(&path, b"first")?;
        let approved = inspect(source.path())?;
        fs::write(&path, b"other")?;
        let task = tempfile::tempdir()?;
        let mismatch = prepare(source.path(), task.path(), &approved)
            .err()
            .unwrap();
        assert!(mismatch.to_string().contains("approved version"));
        assert_eq!(fs::read(path)?, b"other");
        let not_empty = prepare(source.path(), task.path(), &approved)
            .err()
            .unwrap();
        assert!(not_empty.to_string().contains("must be empty"));
        assert_eq!(fs::read(task.path().join("content"))?, b"other");
        Ok(())
    }

    #[test]
    fn cancels_during_file_copy_and_preserves_the_original() -> Result<()> {
        let source = tempfile::tempdir()?;
        let file = source.path().join("content");
        let content = vec![b'x'; 256 * 1024];
        fs::write(&file, &content)?;
        let approved = inspect(source.path())?;
        let work = tempfile::tempdir()?;
        let partial = work.path().join("content");

        let error = prepare_with_cancel(source.path(), work.path(), &approved, || {
            fs::metadata(&partial).is_ok_and(|metadata| metadata.len() > 0)
        })
        .expect_err("stop after writing the first chunk");

        assert!(format!("{error:#}").contains("Host task preparation was cancelled"));
        let written = fs::metadata(partial)?.len();
        assert!(written > 0 && written < content.len() as u64);
        assert_eq!(fs::read(file)?, content);
        Ok(())
    }

    #[test]
    fn verifies_permissions_without_scanning_other_admin_files() -> Result<()> {
        let source = tempfile::tempdir()?;
        let root = source.path();
        files(root)?;
        let before = inspect(root)?;
        fs::create_dir(root.join("submodule/.vanora"))?;
        fs::write(root.join("submodule/.vanora/private.json"), b"ignored")?;
        assert_eq!(before.sha256, inspect(root)?.sha256);

        let permissions = br#"{"ask":["Bash(example)"]}"#;
        fs::write(root.join(".vanora/permissions.json"), permissions)?;
        fs::write(root.join("submodule/.vanora/permissions.json"), b"{}")?;
        let approved = inspect(root)?;
        assert_eq!(before.files + 2, approved.files);
        assert_ne!(before.sha256, approved.sha256);

        let work = tempfile::tempdir()?;
        prepare(root, work.path(), &approved)?;
        assert_eq!(
            fs::read(work.path().join(".vanora/permissions.json"))?,
            permissions
        );
        assert_eq!(
            fs::read(work.path().join("submodule/.vanora/permissions.json"))?,
            b"{}"
        );
        assert!(!work.path().join(".vanora/settings.json").exists());
        assert!(!work.path().join("submodule/.vanora/private.json").exists());
        Ok(())
    }

    #[test]
    fn reports_large_result_files_with_digest_and_length() -> Result<()> {
        let source = tempfile::tempdir()?;
        let work = tempfile::tempdir()?;
        let baseline = prepare(source.path(), work.path(), &inspect(source.path())?)?;
        let size = MAX_REVIEW_CONTENT_BYTES as u64 + 1;
        File::create(work.path().join("large"))?.set_len(size)?;
        let result = changes(work.path(), &baseline)?.files;
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].after.as_ref().unwrap().bytes, size);
        assert!(result[0].content_base64.is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn refuses_links_and_preserves_executable_without_setid() -> Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let source = tempfile::tempdir()?;
        fs::write(source.path().join("script"), b"echo test")?;
        fs::set_permissions(
            source.path().join("script"),
            fs::Permissions::from_mode(0o4755),
        )?;
        let work = tempfile::tempdir()?;
        let approved = inspect(source.path())?;
        prepare(source.path(), work.path(), &approved)?;
        let mode = fs::metadata(work.path().join("script"))?
            .permissions()
            .mode();
        assert_eq!(mode & 0o7777, 0o755);

        symlink(work.path(), source.path().join("external"))?;
        assert!(format!("{:#}", inspect(source.path()).err().unwrap()).contains("symbolic links"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn refuses_to_follow_admin_directory_symlink() -> Result<()> {
        use std::os::unix::fs::symlink;

        let source = tempfile::tempdir()?;
        let external = tempfile::tempdir()?;
        fs::write(external.path().join("permissions.json"), b"{}")?;
        symlink(external.path(), source.path().join(".vanora"))?;
        assert!(format!("{:#}", inspect(source.path()).err().unwrap()).contains("symbolic links"));
        Ok(())
    }
}
