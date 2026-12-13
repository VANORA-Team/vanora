//! Files on the session host used by long goal objectives and attached images.

use std::{
    ffi::OsStr,
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::runtime::goal::MAX_GOAL_TITLE_CHARS;
use crate::runtime::host_task_files::Directory as AnchoredDirectory;

const OBJECTIVE: &str = "goal-objective.md";
// The edit reply must fit the same transport as the submitted text.
const MAX_OBJECTIVE_BYTES: usize = crate::protocol::MAX_WEBSOCKET_MESSAGE_BYTES;

#[derive(Clone)]
pub(crate) struct GoalFiles {
    workspace: PathBuf,
}

impl GoalFiles {
    pub(crate) fn new(workspace: PathBuf) -> Self {
        Self { workspace }
    }

    fn attachments(&self, create: bool) -> Result<Directory> {
        Directory::workspace(&self.workspace)?
            .child(".vanora", create, false)?
            .child("goal-attachments", create, false)
    }

    pub(crate) fn read(&self, id: Uuid) -> Result<String> {
        let directory = self
            .attachments(false)?
            .child(&id.to_string(), false, false)?;
        let file = directory.file(OBJECTIVE, false)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            bail!("goal objective must be a regular file");
        }
        if metadata.len() > MAX_OBJECTIVE_BYTES as u64 {
            bail!("goal objective is too large to open in the editor");
        }
        #[cfg(unix)]
        if std::os::unix::fs::MetadataExt::nlink(&metadata) != 1 {
            bail!("goal objective must not be a hard link");
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::{
                BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
            };
            let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
            // The file remains open and the API initializes the buffer on success.
            if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            if unsafe { info.assume_init() }.nNumberOfLinks != 1 {
                bail!("goal objective must not be a hard link");
            }
        }
        let mut text = String::new();
        file.take((MAX_OBJECTIVE_BYTES + 1) as u64)
            .read_to_string(&mut text)
            .context("read UTF-8 goal objective")?;
        if text.len() > MAX_OBJECTIVE_BYTES {
            bail!("goal objective is too large to open in the editor");
        }
        Ok(text)
    }
}

/// A mutation owns just the files it created. Dropping a failed draft releases
/// those files. Published files remain available to old turns and session forks.
pub(crate) struct PreparedGoalFiles {
    parent: Directory,
    directory: Directory,
    id: Uuid,
    files: Vec<String>,
    pub(crate) objective_file: Option<Uuid>,
    published: bool,
}

impl PreparedGoalFiles {
    pub(crate) fn prepare(
        store: Option<&GoalFiles>,
        input: &mut Map<String, Value>,
    ) -> Result<Option<Self>> {
        let images = match input.remove("images") {
            Some(Value::Array(images)) => crate::runtime::parse_image_contents(&images)?,
            Some(_) => bail!("goal images must be an array"),
            None => Vec::new(),
        };
        let title = input
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if images.is_empty() && title.chars().count() <= MAX_GOAL_TITLE_CHARS {
            return Ok(None);
        }
        if title.is_empty() {
            bail!("goal attachments require an objective");
        }
        let store = store.context("goal attachments require a filesystem on the session host")?;
        let parent = store
            .attachments(true)
            .context("open goal attachments directory")?;
        let id = Uuid::new_v4();
        let directory = parent.child(&id.to_string(), true, true)?;
        let mut draft = Self {
            parent,
            directory,
            id,
            files: vec![],
            objective_file: None,
            published: false,
        };
        let mut objective = title.to_owned();
        if !images.is_empty() {
            objective.push_str("\n\nReferenced image files:");
            for (index, image) in images.iter().enumerate() {
                let extension = match image.mime_type() {
                    "image/jpeg" => "jpg",
                    "image/png" => "png",
                    "image/webp" => "webp",
                    "image/gif" => "gif",
                    "image/bmp" => "bmp",
                    other => bail!("unsupported goal image format {other}"),
                };
                let name = format!("image-{}.{extension}", index + 1);
                draft.write(&name, image.as_bytes())?;
                objective.push_str(&format!(
                    "\n- [Image #{}]: .vanora/goal-attachments/{id}/{name}",
                    index + 1
                ));
            }
        }
        if objective.chars().count() > MAX_GOAL_TITLE_CHARS {
            if objective.len() > MAX_OBJECTIVE_BYTES {
                bail!(
                    "goal objective exceeds the editor transport limit of {MAX_OBJECTIVE_BYTES} bytes"
                );
            }
            ensure_edit_reply_fits(&objective)?;
            draft.write(OBJECTIVE, objective.as_bytes())?;
            draft.objective_file = Some(id);
            objective = format!(
                "Read the goal objective file at .vanora/goal-attachments/{id}/{OBJECTIVE} before continuing."
            );
        }
        input.insert("title".to_owned(), Value::String(objective));
        Ok(Some(draft))
    }

    fn write(&mut self, name: &str, bytes: &[u8]) -> Result<()> {
        let mut file = self.directory.file(name, true)?;
        self.files.push(name.to_owned());
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    }

    pub(crate) fn publish(&mut self) {
        self.published = true;
    }
}

pub(crate) fn ensure_edit_reply_fits(text: &str) -> Result<()> {
    // Include the JSON-escaped body, response envelope and escaped request ID.
    let overhead = 256 + 6 * crate::protocol::MAX_RPC_REQUEST_ID_BYTES;
    let bytes = crate::protocol::serialized_json_size(&text)?.saturating_add(overhead);
    anyhow::ensure!(
        bytes <= crate::protocol::MAX_WEBSOCKET_MESSAGE_BYTES,
        "goal text exceeds the editable RPC response limit"
    );
    Ok(())
}

impl Drop for PreparedGoalFiles {
    fn drop(&mut self) {
        if !self.published {
            for name in &self.files {
                self.directory.remove(name, false);
            }
            #[cfg(windows)]
            drop(self.directory.locks.pop());
            self.parent.remove(&self.id.to_string(), true);
        }
    }
}

/// Walk from the session's local workspace. Relative operations use directory
/// handles on Unix. On Windows hold each directory open without delete sharing
/// and reject reparse points so a directory cannot be swapped during use.
struct Directory {
    inner: AnchoredDirectory,
    #[cfg(windows)]
    locks: Vec<std::sync::Arc<File>>,
}

impl Directory {
    fn workspace(root: &Path) -> Result<Self> {
        Self::wrap(AnchoredDirectory::open(root)?, None)
    }

    fn wrap(inner: AnchoredDirectory, _parent: Option<&Self>) -> Result<Self> {
        #[cfg(windows)]
        let locks = {
            use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
                FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
            };
            let mut locks = _parent
                .map(|parent| parent.locks.clone())
                .unwrap_or_default();
            let handle = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .open(&inner.path)?;
            let metadata = handle.metadata()?;
            if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || !metadata.is_dir()
            {
                bail!(
                    "unexpected goal attachments directory {}",
                    inner.path.display()
                );
            }
            locks.push(std::sync::Arc::new(handle));
            locks
        };
        Ok(Self {
            inner,
            #[cfg(windows)]
            locks,
        })
    }

    fn child(&self, name: &str, create: bool, exclusive: bool) -> Result<Self> {
        let name = OsStr::new(name);
        let path = self.inner.path.join(name);
        let open = || -> Result<AnchoredDirectory> {
            let (file, metadata) = self.inner.open_child(name, &path)?;
            anyhow::ensure!(
                metadata.is_dir(),
                "expected goal directory {}",
                path.display()
            );
            Ok(AnchoredDirectory::from_opened(path.clone(), file))
        };
        let dir = if exclusive {
            self.inner.create_directory(name)?
        } else if create {
            match self.inner.create_directory(name) {
                Ok(dir) => dir,
                Err(error) => open().with_context(|| error)?,
            }
        } else {
            open()?
        };
        Self::wrap(dir, Some(self))
    }

    fn file(&self, name: &str, create: bool) -> Result<File> {
        let name = OsStr::new(name);
        if create {
            self.inner.create_file(name)
        } else {
            let path = self.inner.path.join(name);
            Ok(self.inner.open_child(name, &path)?.0)
        }
    }

    fn remove(&self, name: &str, directory: bool) {
        #[cfg(unix)]
        {
            use rustix::fs::{AtFlags, unlinkat};
            let flags = if directory {
                AtFlags::REMOVEDIR
            } else {
                AtFlags::empty()
            };
            let _ = unlinkat(&self.inner.handle, name, flags);
        }
        #[cfg(windows)]
        {
            let path = self.inner.path.join(name);
            if directory {
                let _ = std::fs::remove_dir(path);
            } else {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::GoalState;
    use serde_json::json;

    #[test]
    fn long_goal_text_and_images_round_trip_through_the_host() {
        let workspace = tempfile::tempdir().unwrap();
        let files = GoalFiles::new(workspace.path().to_owned());
        let mut goal = GoalState::default();
        let text = "目标".repeat(MAX_GOAL_TITLE_CHARS);
        let image = crate::runtime::parse_image_contents(&[json!({
            "type":"image", "mimeType":"image/gif", "data":"R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw=="
        })]).unwrap().remove(0);
        let result = goal
            .apply_user_action(
                &json!({
                    "action": "set", "objective": text, "images": [image.to_rpc_value()]
                }),
                Some(&files),
                &mut |_| Ok(()),
            )
            .unwrap();
        let current = result.goal.current().unwrap();
        let folder = current.objective_file.unwrap();
        let attachment = format!(".vanora/goal-attachments/{folder}");
        assert_eq!(
            current.title,
            format!("Read the goal objective file at {attachment}/{OBJECTIVE} before continuing.")
        );
        assert_eq!(
            std::fs::read(workspace.path().join(&attachment).join("image-1.gif")).unwrap(),
            image.as_bytes()
        );
        let read = json!({"action": "read_objective", "expected_goal_id":current.id});
        let edited = goal
            .apply_user_action(&read, Some(&files), &mut |_| panic!("read persisted"))
            .unwrap();
        let expected =
            format!("{text}\n\nReferenced image files:\n- [Image #1]: {attachment}/image-1.gif");
        assert_eq!(edited.objective_text.as_deref(), Some(expected.as_str()));

        let path = workspace.path().join(&attachment).join(OBJECTIVE);
        std::fs::write(&path, "body edited on host").unwrap();
        let reread = goal
            .apply_user_action(&read, Some(&files), &mut |_| panic!("read persisted"))
            .unwrap();
        assert_eq!(
            reread.objective_text.as_deref(),
            Some("body edited on host")
        );
        goal.apply_user_action(
            &json!({"action":"edit","objective": current.title}),
            Some(&files),
            &mut |_| Ok(()),
        )
        .unwrap();
        assert_eq!(goal.current().unwrap().objective_file, None);
        assert_eq!(
            goal.apply_user_action(&read, Some(&files), &mut |_| Ok(()))
                .unwrap()
                .objective_text,
            Some(current.title.clone())
        );
        assert!(path.is_file());
    }

    #[test]
    fn rejected_goal_file_write_leaves_the_prior_goal_and_files_intact() {
        let workspace = tempfile::tempdir().unwrap();
        let store = GoalFiles::new(workspace.path().to_owned());
        let mut goal = GoalState::default();
        goal.apply_user_action(
            &json!({"action":"set","objective":"existing"}),
            Some(&store),
            &mut |_| Ok(()),
        )
        .unwrap();
        let original = goal.clone();
        let failed = json!({"action":"replace","expected_goal_id":1,"objective":"x".repeat(4001)});
        assert!(
            goal.apply_user_action(&failed, Some(&store), &mut |_| bail!("disk full"))
                .is_err()
        );
        assert_eq!(goal, original);
        let attachments = workspace.path().join(".vanora/goal-attachments");
        assert_eq!(std::fs::read_dir(attachments).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn goal_files_reject_redirected_directories_symlinks_and_hard_links() {
        let workspace = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let store = GoalFiles::new(workspace.path().to_owned());
        let mut goal = GoalState::default();
        let request = json!({"action":"set","objective":"x".repeat(4001)});
        let admin = workspace.path().join(".vanora");
        std::os::unix::fs::symlink(elsewhere.path(), &admin).unwrap();
        assert!(
            goal.apply_user_action(&request, Some(&store), &mut |_| Ok(()))
                .is_err()
        );
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
        std::fs::remove_file(&admin).unwrap();
        goal.apply_user_action(&request, Some(&store), &mut |_| Ok(()))
            .unwrap();
        let id = goal.current().unwrap().objective_file.unwrap();
        let objective = admin
            .join("goal-attachments")
            .join(id.to_string())
            .join(OBJECTIVE);
        let private = elsewhere.path().join("private");
        std::fs::write(&private, "private contents").unwrap();
        std::fs::remove_file(&objective).unwrap();
        std::os::unix::fs::symlink(&private, &objective).unwrap();
        assert!(store.read(id).is_err());
        std::fs::remove_file(&objective).unwrap();
        std::fs::hard_link(&private, &objective).unwrap();
        assert!(store.read(id).is_err());
        assert_eq!(
            std::fs::read_to_string(private).unwrap(),
            "private contents"
        );
    }
}
