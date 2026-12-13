//! Native file I/O that verifies the target through an open parent directory.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::paths::{ensure_inside_task, path_in_project_config, starts_with_native};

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

pub(super) fn read_text_nofollow(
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
    if crate::runtime::permissions::is_protected_path(&verified_target) {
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

pub(super) fn write_file_nofollow(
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
    if crate::runtime::permissions::is_protected_path(&verified_target) {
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
