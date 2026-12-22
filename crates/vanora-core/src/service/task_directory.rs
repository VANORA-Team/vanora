//! The directories delegated Host tasks run in.
//!
//! Admission records which directory the user approved, and the session that
//! runs the task checks that the path still names it before it opens.

use std::{
    fs,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::protocol::host_task::{HostTaskExecution, HostTaskRecord};
use crate::runtime::workspace_trust::resolve_workspace;

pub(crate) const OWNER_TASK_SUBMITTER: &str = "owner";

const MAX_DIRECTORY_PATH_BYTES: usize = 4096;

#[cfg(windows)]
pub(crate) fn is_local_windows_drive(letter: u8) -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        #[link_name = "GetDriveTypeW"]
        fn get_drive_type(root: *const u16) -> u32;
    }
    let root = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
    // SAFETY: The NUL-terminated UTF-16 buffer remains valid for the call.
    let kind = unsafe { get_drive_type(root.as_ptr()) };
    // Removable, fixed and RAM disks are local; skip network and optical drives.
    matches!(kind, 2 | 3 | 6)
}

pub(crate) fn valid_directory_text(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= MAX_DIRECTORY_PATH_BYTES
        && !path.chars().any(char::is_control)
}

pub(crate) fn target_directory(text: &str) -> Result<PathBuf> {
    let path = check_target_directory_path(text)?;
    ensure_canonical_directory(path)?;
    Ok(path.to_owned())
}

pub(crate) fn check_target_directory_path(text: &str) -> Result<&Path> {
    let path = Path::new(text);
    ensure!(
        valid_directory_text(text) && path.is_absolute() && path.file_name().is_some(),
        "Select an absolute directory below a filesystem root on this Host."
    );
    #[cfg(windows)]
    {
        ensure!(
            matches!(path.components().next(), Some(Component::Prefix(prefix))
                if matches!(prefix.kind(), std::path::Prefix::Disk(letter) if is_local_windows_drive(letter))),
            "Select a directory on a local drive."
        );
        let folded = text.to_ascii_uppercase();
        ensure!(
            !["SystemRoot", "ProgramFiles", "ProgramFiles(x86)", "ProgramData"]
                .into_iter()
                .filter_map(std::env::var_os)
                .filter(|base| !base.is_empty())
                .any(|base| Path::new(&folded).starts_with(base.to_string_lossy().to_ascii_uppercase())),
            "Windows system directories cannot run Host tasks."
        );
    }
    #[cfg(unix)]
    ensure!(
        !["/dev", "/proc", "/sys"]
            .iter()
            .any(|root| path.starts_with(root)),
        "System device and process directories cannot run Host tasks."
    );
    ensure!(
        !path.components().any(|component| match component {
            Component::ParentDir | Component::CurDir => true,
            Component::Normal(name) => {
                let name = name.to_string_lossy();
                [".git", ".vanora"]
                    .iter()
                    .any(|part| name.eq_ignore_ascii_case(part))
                    || (cfg!(windows) && name.contains(':'))
            }
            _ => false,
        }),
        "Select a directory without dot segments, protected metadata, or special paths."
    );
    Ok(path)
}

pub(crate) fn ensure_canonical_directory(path: &Path) -> Result<()> {
    // Walk only the selected path, not the directory contents. A junction or
    // symlink is not an approved root, even if it appears in a browse response.
    let ancestors: Vec<_> = path.ancestors().collect();
    for ancestor in ancestors.into_iter().rev() {
        let metadata = fs::symlink_metadata(ancestor)
            .with_context(|| format!("inspect Host task directory {}", ancestor.display()))?;
        ensure!(
            metadata.is_dir() && !is_redirect(&metadata),
            "Host task path {} is not a real directory",
            ancestor.display()
        );
    }
    ensure!(
        resolve_workspace(path)?.as_os_str() == path.as_os_str(),
        "The selected Host task path changed. Select its current directory and confirm again."
    );
    Ok(())
}

fn is_redirect(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}

// This identity belongs to the local execution record, not the wire request.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) enum DirectoryIdentity {
    #[cfg(unix)]
    Unix { device: u64, inode: u64 },
    #[cfg(windows)]
    Windows { volume: u64, file_id: [u8; 16] },
}

impl DirectoryIdentity {
    pub(crate) fn read(path: &Path) -> Result<Self> {
        Self::read_platform(path)
            .with_context(|| format!("identify Host task directory {}", path.display()))
    }

    #[cfg(unix)]
    fn read_platform(path: &Path) -> Result<Self> {
        use std::os::unix::fs::MetadataExt;

        let metadata = fs::symlink_metadata(path)?;
        ensure!(metadata.is_dir(), "Host task root is not a real directory");
        Ok(Self::Unix {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    #[cfg(windows)]
    fn read_platform(path: &Path) -> Result<Self> {
        use std::{
            ffi::c_void,
            os::windows::{
                fs::OpenOptionsExt,
                io::{AsRawHandle, RawHandle},
            },
        };

        // FileIdInfo gives the volume serial and the full file ID, including on ReFS.
        #[repr(C)]
        #[derive(Default)]
        struct FileIdInfo {
            volume: u64,
            file_id: [u8; 16],
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            #[link_name = "GetFileInformationByHandleEx"]
            fn get_file_information_by_handle_ex(
                handle: RawHandle,
                class: i32,
                information: *mut c_void,
                size: u32,
            ) -> i32;
        }
        const FILE_ID_INFO_CLASS: i32 = 18;
        const FILE_READ_ATTRIBUTES: u32 = 0x0080;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        let directory = fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let metadata = directory.metadata()?;
        ensure!(
            metadata.is_dir() && !is_redirect(&metadata),
            "Host task root is not a real directory"
        );
        let mut info = FileIdInfo::default();
        // SAFETY: The directory handle is live and the initialized out buffer has
        // the layout and size of FILE_ID_INFO for this information class.
        let success = unsafe {
            get_file_information_by_handle_ex(
                directory.as_raw_handle(),
                FILE_ID_INFO_CLASS,
                (&raw mut info).cast(),
                size_of::<FileIdInfo>() as u32,
            )
        };
        if success == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(Self::Windows {
            volume: info.volume,
            file_id: info.file_id,
        })
    }

    pub(crate) fn verify(self, path: &Path) -> Result<()> {
        ensure!(
            Self::read(path)? == self,
            "The selected Host task directory changed. Select its current directory and confirm again."
        );
        Ok(())
    }
}

pub(crate) fn ensure_separate_directory(directory: &Path, control_dir: &Path) -> Result<()> {
    ensure!(
        !directory.starts_with(control_dir) && !control_dir.starts_with(directory),
        "The Host task directory overlaps Core control data."
    );
    Ok(())
}

pub(crate) fn check_task_control_metadata(directory: &Path, trusted: bool) -> Result<()> {
    // Trusted tasks may read these paths before the sandbox starts. Do not
    // hand a linked or special control file to the normal resource loaders.
    let config = directory.join(".vanora");
    let mut entries = vec![(config.clone(), true)];
    if trusted {
        entries.extend([
            (config.join("settings.json"), false),
            (config.join("permissions.json"), false),
        ]);
    }
    for (path, directory) in entries {
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).with_context(|| format!("inspect {}", path.display())),
        };
        ensure!(
            !is_redirect(&metadata)
                && if directory {
                    metadata.is_dir()
                } else {
                    metadata.is_file()
                },
            "Host task metadata {} is linked or special",
            path.display()
        );
    }
    Ok(())
}

pub(crate) fn revalidate_task_directory(
    task: &HostTaskRecord,
    identity: Option<DirectoryIdentity>,
) -> Result<()> {
    let Some(execution) = &task.request.execution else {
        return Ok(());
    };
    let path = task
        .working_directory
        .as_deref()
        .context("missing Host task working directory")?;
    ensure!(
        path == task.checkout,
        "the Host task working directory differs from its execution root"
    );
    match execution {
        HostTaskExecution::Directory { path: approved } => ensure!(
            path == approved,
            "the Host task working directory differs from the approved directory"
        ),
        HostTaskExecution::Temporary => ensure!(
            Path::new(path).file_name().is_some_and(|name| {
                name.to_string_lossy()
                    .starts_with(&format!("vanora-host-task-{}-", task.id))
            }),
            "the Host task temporary directory is not associated with this task"
        ),
    }
    let directory = target_directory(path)?;
    identity
        .context("missing approved Host task directory identity")?
        .verify(&directory)?;
    check_task_control_metadata(&directory, task.request.trust_workspace)
}
