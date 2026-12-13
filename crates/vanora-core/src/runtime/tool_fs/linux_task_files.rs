//! Directory-relative file mutations for delegated Linux tasks.

use std::{
    ffi::OsStr,
    fs::File,
    io::{Read, Write},
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use rustix::{
    fd::OwnedFd,
    fs::{AtFlags, FileType, Mode, OFlags, Stat, fstat, mkdirat, openat, statat},
    io::{Errno, fcntl_dupfd_cloexec},
};

#[derive(Debug)]
pub(super) struct TaskFiles {
    checkout: PathBuf,
    directory: File,
}

impl TaskFiles {
    pub(super) fn open(checkout: &Path) -> Result<Self> {
        Ok(Self {
            checkout: checkout.to_owned(),
            directory: crate::runtime::host_task_files::open_task_directory(checkout)
                .context("open private Host task checkout")?,
        })
    }

    pub(super) fn prepare_parent(&self, path: &Path, create: bool) -> Result<()> {
        self.parent(path, create)?;
        Ok(())
    }

    pub(super) fn read_text(&self, path: &Path) -> Result<String> {
        let (parent, name) = self.parent(path, false)?;
        let mut file = open_file(&parent, name, OFlags::RDONLY, false)
            .with_context(|| format!("open Host task edit target {}", path.display()))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub(super) fn write(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        let (parent, name) = self.parent(path, false)?;
        let mut file = open_file(&parent, name, OFlags::WRONLY, true)
            .with_context(|| format!("open Host task write target {}", path.display()))?;
        file.set_len(0)?;
        file.write_all(bytes)?;
        Ok(())
    }

    fn parent<'a>(&self, path: &'a Path, create: bool) -> Result<(OwnedFd, &'a OsStr)> {
        let relative = path
            .strip_prefix(&self.checkout)
            .context("path escapes the Host task checkout")?;
        let name = relative.file_name().context("task path has no file name")?;
        let parent = relative.parent().context("task path has no parent")?;
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut current = fcntl_dupfd_cloexec(&self.directory, 0)?;
        for component in parent.components() {
            let Component::Normal(component) = component else {
                anyhow::bail!("invalid component in Host task path: {}", path.display());
            };
            current = match openat(&current, component, flags, Mode::empty()) {
                Err(Errno::NOENT) if create => {
                    match mkdirat(&current, component, Mode::from_bits_truncate(0o777)) {
                        Ok(()) | Err(Errno::EXIST) => {}
                        Err(error) => return Err(error).context("create Host task parent"),
                    }
                    openat(&current, component, flags, Mode::empty())
                }
                opened => opened,
            }
            .with_context(|| format!("open Host task parent {}", path.display()))?;
        }
        Ok((current, name))
    }
}

fn open_file(parent: &OwnedFd, name: &OsStr, access: OFlags, create: bool) -> Result<File> {
    let flags = access | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let (handle, inspected) = match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(inspected) => {
            check_regular(&inspected)?;
            // Truncation belongs after the opened inode has passed every check.
            (openat(parent, name, flags, Mode::empty())?, Some(inspected))
        }
        Err(Errno::NOENT) if create => (
            openat(
                parent,
                name,
                flags | OFlags::CREATE | OFlags::EXCL,
                Mode::from_bits_truncate(0o666),
            )?,
            None,
        ),
        Err(error) => return Err(error.into()),
    };
    let opened = fstat(&handle)?;
    check_regular(&opened)?;
    if let Some(inspected) = inspected {
        ensure!(
            opened.st_dev == inspected.st_dev && opened.st_ino == inspected.st_ino,
            "Host task file changed as it was opened"
        );
    }
    Ok(File::from(handle))
}

fn check_regular(stat: &Stat) -> Result<()> {
    ensure!(
        FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile && stat.st_nlink == 1,
        "Host task write and edit require a regular file without other hard links"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use super::super::ToolWorkspace;

    #[tokio::test]
    async fn delegated_mutations_recheck_the_checkout_when_opening_files() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let original = directory.path().join("original");
        let checkout = directory.path().join("checkout");
        fs::create_dir(&original)?;
        fs::create_dir(&checkout)?;
        fs::write(original.join("input.txt"), "original")?;
        let workspace = ToolWorkspace::local_for_session(&checkout, false, Some(&checkout))?;
        let files = &workspace.file_system;

        let target = files
            .resolve_for_write(&workspace.root, "nested/input.txt")
            .await?;
        files.prepare_write(&workspace.root, &target).await?;
        files.write(&target, b"verified".to_vec()).await?;
        assert_eq!(files.read_text(&target).await?, "verified");

        // A checked path remains only a name until the backend opens it.
        files.verify_write(&workspace.root, &target).await?;
        fs::remove_file(checkout.join("nested/input.txt"))?;
        symlink(
            original.join("input.txt"),
            checkout.join("nested/input.txt"),
        )?;
        assert!(files.write(&target, b"rejected".to_vec()).await.is_err());
        assert!(files.read_text(&target).await.is_err());

        fs::remove_file(checkout.join("nested/input.txt"))?;
        fs::hard_link(
            original.join("input.txt"),
            checkout.join("nested/input.txt"),
        )?;
        assert!(files.write(&target, b"rejected".to_vec()).await.is_err());
        assert!(files.read_text(&target).await.is_err());

        let new_file = files
            .resolve_for_write(&workspace.root, "nested/new/extra.txt")
            .await?;
        fs::rename(checkout.join("nested"), checkout.join("saved-nested"))?;
        symlink(&original, checkout.join("nested"))?;
        assert!(
            files
                .prepare_write(&workspace.root, &new_file)
                .await
                .is_err()
        );
        assert!(files.write(&target, b"rejected".to_vec()).await.is_err());
        assert!(files.read_text(&target).await.is_err());
        assert_eq!(fs::read_to_string(original.join("input.txt"))?, "original");
        assert!(!original.join("new").exists());
        Ok(())
    }
}
