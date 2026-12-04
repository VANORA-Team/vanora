//! Content verification and isolated local files for delegated work.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fmt::{self, Write as _},
    fs::{self, File, Metadata},
    io::{Read, Seek, Write},
    path::{Component, Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
use vanora_protocol::host_task::{
    HOST_TASK_CODE_PROBE_PROFILE, HostTaskCodeFingerprint, HostTaskCodePresence, HostTaskCodeProbe,
    HostTaskFile, HostTaskFileChange, HostTaskVersion,
};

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

#[derive(Clone, Copy)]
struct CodeProbeLimits {
    entries: usize,
    bytes: u64,
    depth: usize,
    duration: Duration,
}

const CODE_PROBE_LIMITS: CodeProbeLimits = CodeProbeLimits {
    entries: 8_192,
    bytes: 64 * 1024 * 1024,
    depth: 32,
    duration: Duration::from_secs(2),
};

/// Look for local code or project markers and compare complete, bounded code trees.
///
/// Presence is based on recognized regular filenames, not VCS metadata. The
/// comparison covers ordinary relative paths (including empty directories) and
/// file bytes under this probe's exclusion profile, not the legacy task copy.
/// It is a diagnostic, not a snapshot or proof of an approved task version.
pub fn probe_code(root: &Path) -> HostTaskCodeProbe {
    probe_code_with_limits(root, CODE_PROBE_LIMITS)
}

fn probe_code_with_limits(root: &Path, limits: CodeProbeLimits) -> HostTaskCodeProbe {
    let started = Instant::now();
    // Check between operations; an individual OS filesystem call cannot be preempted.
    let check_time = || {
        ensure!(
            started.elapsed() < limits.duration,
            "code probe exceeded its time limit"
        );
        Ok(())
    };
    let mut probe = CodeProbe {
        limits,
        entries_left: limits.entries,
        present: false,
        version: TreeVersion::with_domain(b"vanora-host-task-code-probe-v1\0"),
    };
    let result = Directory::open_for_code_probe(root, &check_time)
        .and_then(|root| probe.walk(&root, "", 0, &check_time))
        .and_then(|()| check_time());
    // A partial walk can establish presence but never absence or equivalence.
    match (result, probe.present) {
        (Ok(()), false) => HostTaskCodeProbe::empty(),
        (Ok(()), true) => HostTaskCodeProbe {
            presence: HostTaskCodePresence::Present,
            fingerprint: Some(HostTaskCodeFingerprint {
                profile: HOST_TASK_CODE_PROBE_PROFILE.to_owned(),
                version: probe.version.finish(),
            }),
            detail: None,
        },
        (Err(error), present) => {
            let mut incomplete = HostTaskCodeProbe::unknown(error.to_string());
            if present {
                incomplete.presence = HostTaskCodePresence::Present;
            }
            incomplete
        }
    }
}

struct CodeProbe {
    limits: CodeProbeLimits,
    entries_left: usize,
    present: bool,
    version: TreeVersion,
}

impl CodeProbe {
    fn walk(
        &mut self,
        directory: &Directory,
        prefix: &str,
        depth: usize,
        check_time: &impl Fn() -> Result<()>,
    ) -> Result<()> {
        check_time()?;
        ensure!(
            depth <= self.limits.depth,
            "code probe exceeded its depth limit"
        );
        let modified = directory
            .modified()
            .context("could not inspect code probe directory")?;
        let mut names = Vec::new();
        directory.visit_names(check_time, |name| {
            // Count every enumerated entry, including those we will not open.
            ensure!(self.entries_left > 0, "code probe exceeded its entry limit");
            self.entries_left -= 1;
            let name = name
                .to_str()
                .context("code probe found a non-Unicode path")?;
            if !excluded_from_code_probe(name) {
                ensure!(
                    !name.contains('\\'),
                    "code probe found a path with a backslash"
                );
                names.push(name.to_owned());
            }
            Ok(())
        })?;
        names.sort_unstable();
        for name in names {
            check_time()?;
            let path = directory.path.join(&name);
            let (mut file, metadata) = directory
                .open_child(OsStr::new(&name), &path)
                .context("code probe found an unreadable or unsupported entry")?;
            let relative = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            if metadata.is_dir() {
                self.version.record(&relative, None)?;
                self.walk(
                    &directory.probe_child(path, file),
                    &relative,
                    depth + 1,
                    check_time,
                )?;
            } else {
                self.present |= is_code_marker(&name);
                let remaining = self.limits.bytes - self.version.bytes;
                ensure!(
                    metadata.len() <= remaining,
                    "code probe exceeded its byte limit"
                );
                // The reader can consume one extra byte to verify EOF. Finding
                // it invalidates the entire probe, even at the byte limit.
                let identity = scan_file_checked(&mut file, &metadata, None, check_time)
                    .context("code probe could not read a complete file")?;
                self.version.record(&relative, Some(&identity))?;
            }
        }
        check_time()?;
        ensure!(
            modified
                == directory
                    .modified()
                    .context("could not recheck code probe directory")?,
            "code probe directory changed during enumeration"
        );
        Ok(())
    }
}

// These ASCII-case-insensitive basename rules apply at every level below the
// root, regardless of entry type. Do not consult ignore files or project tools:
// the profile must work the same in plain directories and VCS checkouts.
fn excluded_from_code_probe(name: &str) -> bool {
    // VCS, local administration, and common build/dependency/cache output.
    const ADMIN_AND_OUTPUT: &str = "\
        .git .hg .svn .bzr .ds_store thumbs.db target build dist out obj coverage node_modules \
        .cache .cargo-home .gradle .next .nuxt .svelte-kit .turbo .venv venv .tox .nox \
        __pycache__ .pytest_cache .mypy_cache .ruff_cache cmakefiles cmakecache.txt";
    // Common credential stores and sensitive filename conventions, not a secret detector.
    const CREDENTIALS: &str = "\
        .env .envrc .direnv .git-credentials .gitconfig .ssh .gnupg .aws .azure .kube .docker \
        .netrc _netrc .npmrc .pypirc .yarnrc .yarnrc.yml .credentials credentials \
        credentials.json credentials.toml auth.json .secrets secrets secrets.json secrets.toml \
        secrets.yaml secrets.yml id_rsa id_dsa id_ecdsa id_ed25519";
    let name = name.to_ascii_lowercase();
    name == VANORA_DIRECTORY
        || ADMIN_AND_OUTPUT
            .split_ascii_whitespace()
            .any(|excluded| name == excluded)
        || CREDENTIALS
            .split_ascii_whitespace()
            .any(|excluded| name == excluded)
        || name.starts_with(".env.")
        || [".pem", ".key", ".p12", ".pfx", ".jks", ".keystore", ".kdbx"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
}

fn is_code_marker(name: &str) -> bool {
    const PROJECT_FILES: &str = "\
        cargo.toml package.json pyproject.toml requirements.txt pipfile go.mod pom.xml \
        makefile gnumakefile cmakelists.txt dockerfile containerfile meson.build gemfile \
        rakefile composer.json pubspec.yaml";
    const CODE_EXTENSIONS: &str = "\
        rs c h cc cpp cxx hpp m mm go py pyi js mjs cjs jsx ts tsx mts cts vue svelte html css \
        java kt kts scala cs csproj fs swift rb php lua sh bash ps1 dart zig ex exs erl hs clj ml \
        nix sql gradle";
    PROJECT_FILES
        .split_ascii_whitespace()
        .any(|marker| name.eq_ignore_ascii_case(marker))
        || Path::new(name)
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|extension| {
                CODE_EXTENSIONS
                    .split_ascii_whitespace()
                    .any(|marker| extension.eq_ignore_ascii_case(marker))
            })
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
        Self::with_domain(b"vanora-host-task-files-v1\0")
    }

    fn with_domain(domain: &[u8]) -> Self {
        Self {
            hash: Sha256::new_with_prefix(domain),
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
    output: Option<File>,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<HostTaskFile> {
    scan_file_checked(file, metadata, output, &|| check_cancelled(is_cancelled))
}

fn scan_file_checked(
    file: &mut File,
    metadata: &Metadata,
    mut output: Option<File>,
    check: &impl Fn() -> Result<()>,
) -> Result<HostTaskFile> {
    let mut hash = Sha256::new();
    let mut bytes = 0_u64;
    let mut buffer = [0; 64 * 1024];
    let mut reader = file.take(metadata.len().saturating_add(1));
    loop {
        check()?;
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
    #[cfg(windows)]
    probe_guard: Option<std::sync::Arc<ProbeDirectoryGuard>>,
}

#[cfg(windows)]
struct ProbeDirectoryGuard {
    _file: File,
    _parent: Option<std::sync::Arc<Self>>,
}

impl Directory {
    fn probe_child(&self, path: PathBuf, handle: File) -> Self {
        #[cfg(unix)]
        {
            Self::from_opened(path, handle)
        }
        #[cfg(windows)]
        {
            Self {
                path,
                probe_guard: Some(std::sync::Arc::new(ProbeDirectoryGuard {
                    _file: handle,
                    _parent: self.probe_guard.clone(),
                })),
            }
        }
    }

    fn open_for_code_probe(path: &Path, check: &impl Fn() -> Result<()>) -> Result<Self> {
        check()?;
        // Reject links even in the supplied root's ancestors. Canonicalizing
        // the whole path up front would hide those links.
        let path = std::path::absolute(path).context("could not resolve code probe root")?;
        let mut components = path.components().peekable();
        let mut anchor = PathBuf::new();
        while matches!(
            components.peek(),
            Some(Component::Prefix(_) | Component::RootDir)
        ) {
            anchor.push(components.next().expect("peeked component").as_os_str());
        }
        let mut current = Self::open(&anchor).context("could not open code probe root")?;
        #[cfg(windows)]
        {
            let (handle, metadata) = Self::open_windows_path(&current.path, true)?;
            ensure!(metadata.is_dir(), "code probe root must be a directory");
            current = current.probe_child(current.path.clone(), handle);
        }
        for component in components {
            check()?;
            let name = component.as_os_str();
            let child = current.path.join(name);
            let (file, metadata) = current
                .open_child(name, &child)
                .context("could not open code probe root without following links")?;
            ensure!(metadata.is_dir(), "code probe root must be a directory");
            current = current.probe_child(child, file);
        }
        Ok(current)
    }

    fn modified(&self) -> Result<SystemTime> {
        #[cfg(unix)]
        let metadata = self.handle.metadata()?;
        #[cfg(not(unix))]
        let metadata = {
            self.ensure_current_path()?;
            fs::symlink_metadata(&self.path)?
        };
        Ok(metadata.modified()?)
    }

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
        #[cfg(windows)]
        {
            Ok(Self {
                path,
                probe_guard: None,
            })
        }
    }

    #[cfg(unix)]
    pub(crate) fn from_opened(path: PathBuf, handle: File) -> Self {
        Self { path, handle }
    }

    fn names(&self, is_cancelled: &dyn Fn() -> bool) -> Result<Vec<OsString>> {
        let mut names = Vec::new();
        self.visit_names(&|| check_cancelled(is_cancelled), |name| {
            names.push(name.to_owned());
            Ok(())
        })?;
        Ok(names)
    }

    #[cfg(unix)]
    fn visit_names(
        &self,
        check: &impl Fn() -> Result<()>,
        mut visit: impl FnMut(&OsStr) -> Result<()>,
    ) -> Result<()> {
        use std::os::unix::ffi::OsStrExt;
        for entry in rustix::fs::Dir::read_from(&self.handle)? {
            check()?;
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if name != b"." && name != b".." {
                visit(OsStr::from_bytes(name))?;
            }
        }
        Ok(())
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

    #[cfg(windows)]
    pub(crate) fn from_opened(path: PathBuf, _handle: File) -> Self {
        Self {
            path,
            probe_guard: None,
        }
    }

    #[cfg(not(unix))]
    fn visit_names(
        &self,
        check: &impl Fn() -> Result<()>,
        mut visit: impl FnMut(&OsStr) -> Result<()>,
    ) -> Result<()> {
        self.ensure_current_path()?;
        for entry in fs::read_dir(&self.path)? {
            check()?;
            visit(&entry?.file_name())?;
        }
        Ok(())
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
        Self::open_windows_path(path, self.probe_guard.is_some())
    }

    #[cfg(windows)]
    fn open_windows_path(path: &Path, probe: bool) -> Result<(File, Metadata)> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        };

        let metadata = fs::symlink_metadata(path)?;
        if is_redirect(&metadata) || !(metadata.is_file() || metadata.is_dir()) {
            return Err(UnsupportedEntry.into());
        }
        ensure!(
            dunce::canonicalize(path)? == path,
            "task path was redirected"
        );
        let mut options = fs::OpenOptions::new();
        options
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
        if probe {
            // Keep the opened ancestor chain alive for the probe. Do not share
            // rights that would allow renaming or redirecting these directories.
            options.share_mode(FILE_SHARE_READ);
        }
        let file = options.open(path)?;
        if probe {
            verify_windows_probe_handle(&file, path)?;
        }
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

#[cfg(windows)]
fn verify_windows_probe_handle(file: &File, expected: &Path) -> Result<()> {
    use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_NAME_NORMALIZED, GetFinalPathNameByHandleW, VOLUME_NAME_DOS,
    };

    let mut path = vec![0_u16; 260];
    loop {
        // SAFETY: `file` holds the handle and `path` is writable for the supplied length.
        let size = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                path.as_mut_ptr(),
                path.len() as u32,
                FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
            )
        } as usize;
        ensure!(
            size > 0 && size <= 32_768,
            "could not verify the opened code probe path"
        );
        if size >= path.len() {
            path.resize(size + 1, 0);
            continue;
        }
        let opened = PathBuf::from(OsString::from_wide(&path[..size]));
        ensure!(
            dunce::simplified(&opened).as_os_str() == dunce::simplified(expected).as_os_str(),
            "an opened code probe path was redirected"
        );
        return Ok(());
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

    #[test]
    fn code_probe_reports_absence_for_empty_and_non_code_trees() -> Result<()> {
        let workspace = tempfile::tempdir()?;
        let root = dunce::canonicalize(workspace.path())?;
        let empty = probe_code(&root);
        assert_eq!(empty.presence, HostTaskCodePresence::Absent);
        assert!(empty.fingerprint.is_none());

        fs::write(root.join("README.md"), b"notes only")?;
        fs::create_dir(root.join("directory.rs"))?;
        fs::create_dir(root.join("dist"))?;
        fs::write(root.join("dist/generated.js"), b"ignored code")?;
        assert_eq!(probe_code(&root).presence, HostTaskCodePresence::Absent);
        fs::write(root.join("Makefile"), b"all:")?;
        assert_eq!(probe_code(&root).presence, HostTaskCodePresence::Present);
        Ok(())
    }

    #[test]
    fn code_probe_compares_relative_paths_and_contents_without_git() -> Result<()> {
        let a = tempfile::tempdir()?;
        let b = tempfile::tempdir()?;
        let a_root = dunce::canonicalize(a.path())?;
        let b_root = dunce::canonicalize(b.path())?;
        for (root, ignored) in [(&a_root, b"first"), (&b_root, b"other")] {
            fs::create_dir_all(root.join("src/empty"))?;
            fs::write(root.join("src/main.rs"), b"fn main() {}")?;
            fs::write(root.join("README.md"), b"notes")?;
            for dir in [".hg", ".vanora", "node_modules", ".aws"] {
                fs::create_dir(root.join(dir))?;
                fs::write(root.join(dir).join("ignored"), ignored)?;
            }
            fs::write(root.join("credentials.json"), ignored)?;
        }
        for name in [".git", ".ENV", ".env.local", "private.pem"] {
            assert!(excluded_from_code_probe(name));
        }
        let left = probe_code(&a_root);
        let right = probe_code(&b_root);
        assert_eq!(left.presence, HostTaskCodePresence::Present);
        assert_eq!(right.presence, HostTaskCodePresence::Present);
        assert!(left.detail.is_none() && right.detail.is_none());
        let equal = left.fingerprint.expect("complete code tree");
        assert_eq!(equal.version.files, 2);
        assert_eq!(right.fingerprint.as_ref(), Some(&equal));

        fs::write(b_root.join("src/main.rs"), b"fn test() {}")?;
        let changed = probe_code(&b_root).fingerprint.expect("complete code tree");
        assert_eq!(changed.version.bytes, equal.version.bytes);
        assert_ne!(changed, equal);
        fs::write(b_root.join("src/main.rs"), b"fn main() {}")?;
        fs::rename(b_root.join("src/empty"), b_root.join("src/renamed"))?;
        let renamed = probe_code(&b_root).fingerprint.expect("complete code tree");
        assert_ne!(renamed, equal);
        Ok(())
    }

    #[test]
    fn code_probe_does_not_report_partial_fingerprints_on_budget_exhaustion() -> Result<()> {
        let workspace = tempfile::tempdir()?;
        let root = dunce::canonicalize(workspace.path())?;
        fs::create_dir(root.join("target"))?;
        fs::create_dir(root.join("node_modules"))?;
        fs::create_dir(root.join("nested"))?;
        for limits in [
            CodeProbeLimits {
                entries: 1,
                ..CODE_PROBE_LIMITS
            },
            CodeProbeLimits {
                depth: 0,
                ..CODE_PROBE_LIMITS
            },
            CodeProbeLimits {
                duration: Duration::ZERO,
                ..CODE_PROBE_LIMITS
            },
        ] {
            let result = probe_code_with_limits(&root, limits);
            assert_eq!(result.presence, HostTaskCodePresence::Unknown);
            assert!(result.fingerprint.is_none());
            assert!(result.detail.is_some());
        }

        fs::write(root.join("README.md"), b"text")?;
        fs::write(root.join("app.rs"), b"code")?;
        let short = probe_code_with_limits(
            &root,
            CodeProbeLimits {
                bytes: 7,
                ..CODE_PROBE_LIMITS
            },
        );
        assert_eq!(short.presence, HostTaskCodePresence::Present);
        assert!(short.fingerprint.is_none());
        assert!(short.detail.is_some());
        let exact = probe_code_with_limits(
            &root,
            CodeProbeLimits {
                bytes: 8,
                ..CODE_PROBE_LIMITS
            },
        );
        assert_eq!(
            exact.fingerprint.expect("at the byte limit").version.bytes,
            8
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn code_probe_does_not_follow_included_links_or_linked_roots() -> Result<()> {
        use std::os::unix::fs::symlink;

        let workspace = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        let root = dunce::canonicalize(workspace.path())?;
        let outside = dunce::canonicalize(outside.path())?;
        fs::create_dir(outside.join("nested"))?;
        fs::write(outside.join("nested/app.rs"), b"not local code")?;
        symlink(outside.join("nested/app.rs"), root.join("linked.rs"))?;
        let unsupported = probe_code(&root);
        assert_eq!(unsupported.presence, HostTaskCodePresence::Unknown);
        assert!(unsupported.fingerprint.is_none());

        fs::write(root.join("app.rs"), b"local code")?;
        let present = probe_code(&root);
        assert_eq!(present.presence, HostTaskCodePresence::Present);
        assert!(present.fingerprint.is_none());
        symlink(&outside, root.join("linked-dir"))?;
        for linked in [root.join("linked-dir/"), root.join("linked-dir/nested")] {
            let result = probe_code(&linked);
            assert_eq!(result.presence, HostTaskCodePresence::Unknown);
            assert!(result.fingerprint.is_none());
        }
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn code_probe_holds_its_windows_ancestor_directories() -> Result<()> {
        let workspace = tempfile::tempdir()?;
        let root = dunce::canonicalize(workspace.path())?;
        let ancestor = root.join("ancestor");
        let nested = ancestor.join("child");
        fs::create_dir_all(&nested)?;
        let guarded = Directory::open_for_code_probe(&nested, &|| Ok(()))?;
        assert!(fs::rename(&ancestor, root.join("moved")).is_err());
        drop(guarded);
        fs::rename(&ancestor, root.join("moved"))?;
        Ok(())
    }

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
