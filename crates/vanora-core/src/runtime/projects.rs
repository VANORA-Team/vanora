//! Named groups of working directories with shared shell environment variables.
//!
//! A Project is a user-level registry entry that references existing working
//! directories on this host. It owns no directories and changes none of their
//! semantics: each keeps its own trust decision, `.vanora` resources, and
//! session store. A session bound to a Project can reach every member
//! directory with its file tools and shell, and starts shell commands with the
//! Project's environment variables.
//!
//! The registry lives in the Core user configuration directory, next to
//! `settings.json` and `hosts.json`, so every frontend of this Core (terminal,
//! Desktop, IM) edits the same Projects. Environment values are stored
//! encrypted through the same secret vault as provider credentials; a locked
//! vault stores them in plaintext user-only files, as credentials do.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::runtime::{privacy, workspace_trust::resolve_workspace};

/// File name of the Project registry inside the Core user configuration
/// directory.
pub(crate) const PROJECTS_FILE: &str = "projects.json";

/// How many Projects one registry may hold. A Desktop or terminal edits one
/// at a time; the bound keeps a corrupted writer from growing the file
/// without end.
const MAX_PROJECTS: usize = 128;

/// How many working directories one Project may reference.
pub const MAX_DIRECTORIES: usize = 16;

/// How many environment variables one Project may set.
pub const MAX_ENVIRONMENT: usize = 32;

/// Largest `projects.json` accepted. The file holds references and names
/// only, never directory listings.
const MAX_PROJECTS_BYTES: u64 = 256 * 1024;

/// One environment variable of a Project. A `vault` value is stored
/// encrypted and reported to clients as masked.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProjectVariable {
    pub name: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub vault: bool,
}

/// A named group of working directories with its shell environment.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    pub id: String,
    pub name: String,
    /// Canonical working directories. All are peers: none is a primary root.
    pub directories: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variables: Vec<ProjectVariable>,
}

impl Project {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            (1..=MAX_DIRECTORIES).contains(&self.directories.len()),
            "a project holds 1..={MAX_DIRECTORIES} working directories"
        );
        ensure!(
            self.variables.len() <= MAX_ENVIRONMENT,
            "a project sets at most {MAX_ENVIRONMENT} environment variables"
        );
        for variable in &self.variables {
            ensure!(
                valid_variable_name(&variable.name),
                "environment variable name {variable:?} is invalid"
            );
        }
        let mut names: Vec<&str> = self.variables.iter().map(|v| v.name.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        ensure!(
            names.len() == self.variables.len(),
            "project environment variables repeat a name"
        );
        Ok(())
    }
}

/// The registry file's on-disk shape. `version` lets a later format migrate.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
struct ProjectRegistry {
    #[serde(default)]
    version: u32,
    #[serde(default, rename = "projects")]
    projects: Vec<Project>,
}

const REGISTRY_VERSION: u32 = 1;

/// Read and edit the Projects of one Core user configuration directory.
#[derive(Clone)]
pub struct ProjectStore {
    config_dir: PathBuf,
}

impl ProjectStore {
    pub fn new(config_dir: impl Into<PathBuf>) -> Self {
        Self {
            config_dir: config_dir.into(),
        }
    }

    fn path(&self) -> PathBuf {
        self.config_dir.join(PROJECTS_FILE)
    }

    fn vault_dir(&self) -> PathBuf {
        self.config_dir.join("agent")
    }

    /// Read every Project. A missing file is an empty registry; a corrupt
    /// file is an error the frontend reports instead of silently dropping
    /// saved Projects.
    pub fn list(&self) -> Result<Vec<Project>> {
        let bytes = match fs::read(self.path()) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(error).context("read the Vanora projects file");
            }
        };
        ensure!(
            bytes.len() as u64 <= MAX_PROJECTS_BYTES,
            "the Vanora projects file exceeds {MAX_PROJECTS_BYTES} bytes"
        );
        let registry: ProjectRegistry = serde_json::from_slice(&bytes)
            .with_context(|| format!("parse {}", self.path().display()))?;
        ensure!(
            registry.version == REGISTRY_VERSION,
            "the Vanora projects file version {} is unsupported",
            registry.version
        );
        ensure!(
            registry.projects.len() <= MAX_PROJECTS,
            "the Vanora projects file holds more than {MAX_PROJECTS} projects"
        );
        for project in &registry.projects {
            project.validate().with_context(|| {
                format!("project {project:?} in the Vanora projects file is invalid")
            })?;
        }
        Ok(registry.projects)
    }

    /// Save the whole registry. Callers read, edit, and write back under
    /// [`Self::lock`], so a lost update between two editors cannot happen.
    pub fn replace(&self, projects: Vec<Project>) -> Result<()> {
        ensure!(
            projects.len() <= MAX_PROJECTS,
            "at most {MAX_PROJECTS} projects are supported"
        );
        let mut ids: Vec<&str> = projects.iter().map(|p| p.id.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        ensure!(ids.len() == projects.len(), "project IDs repeat");
        for project in &projects {
            project.validate()?;
        }
        let registry = ProjectRegistry {
            version: REGISTRY_VERSION,
            projects,
        };
        let body = serde_json::to_vec_pretty(&registry).context("serialize projects")?;
        let path = self.path();
        let parent = path.parent().context("projects file has no parent")?;
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        let temporary =
            tempfile::NamedTempFile::new_in(parent).context("create a temporary projects file")?;
        use std::io::Write as _;
        let mut file = temporary;
        file.write_all(&body)?;
        file.flush()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        crate::file_replace::persist(file, &path)
            .with_context(|| format!("write {}", path.display()))?;
        Ok(())
    }

    /// Take the shared file lock around one read-edit-write cycle, the way
    /// the settings file does: a separate `.lock` file, so the atomic
    /// replacement of the registry keeps every writer on one lock.
    pub fn lock(&self) -> Result<ProjectsLock<'_>> {
        let path = self.path();
        let parent = path.parent().context("projects file has no parent")?;
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        let mut name = std::ffi::OsString::from(".");
        name.push(path.file_name().context("projects path has no file name")?);
        name.push(".lock");
        let lock_path = parent.join(name);
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let lock = options
            .open(&lock_path)
            .with_context(|| format!("open {}", lock_path.display()))?;
        {
            use fs2::FileExt;
            lock.lock_exclusive()
                .with_context(|| format!("lock {}", lock_path.display()))?;
        }
        Ok(ProjectsLock {
            store: self,
            _file: lock,
        })
    }

    /// Encrypt `value` for the configured vault, when one is available.
    /// A keyless environment stores the value as a plaintext user-only file,
    /// as provider credentials do.
    pub fn encrypt_variable_value(&self, name: &str, value: &str) -> Result<String> {
        let vault = self.vault_dir();
        crate::secret_vault::encrypt_string_if_available(&vault, &projects_aad(name), value)
            .context("encrypt project variable")
    }

    /// Decrypt a stored variable value. Plaintext values pass through, so an
    /// environment without a vault key keeps working.
    pub fn decrypt_variable_value(&self, name: &str, value: &str) -> Result<String> {
        let vault = self.vault_dir();
        crate::secret_vault::decrypt_string_if_encrypted(&vault, &projects_aad(name), value)
            .context("decrypt project variable")
    }
}

/// Exclusive file lock held across one registry edit.
pub struct ProjectsLock<'a> {
    store: &'a ProjectStore,
    _file: std::fs::File,
}

impl ProjectsLock<'_> {
    pub fn list(&self) -> Result<Vec<Project>> {
        self.store.list()
    }

    pub fn replace(&self, projects: Vec<Project>) -> Result<()> {
        self.store.replace(projects)
    }
}

/// Associated data binding an encrypted variable to its Project and name, so
/// a value copied between two entries cannot be decrypted silently.
fn projects_aad(name: &str) -> String {
    format!("vanora-projects:v1:{name}")
}

/// Canonicalize one user-supplied directory for a Project.
///
/// Everything the sandbox and file tools would reject is refused here, at the
/// edit: relative paths, the root folder, directories that disappeared, and
/// paths inside the user's own Vanora data, which shell commands must never
/// reach through a Project.
pub fn canonical_project_directory(raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "a working directory is required");
    let path = expand_home(trimmed)?;
    let resolved = resolve_workspace(&path)
        .with_context(|| format!("resolve project directory {trimmed:?}"))?;
    ensure!(
        resolved.parent().is_some(),
        "the root folder cannot be a working directory"
    );
    let agent_dir =
        crate::runtime::explicit_agent_dir().or_else(|| crate::runtime::resolve_agent_dir().ok());
    if let Some(agent_dir) = agent_dir {
        let agent_dir = privacy::canonicalize_best_effort(&agent_dir).unwrap_or(agent_dir);
        let inside_agent = privacy::canonicalize_best_effort(&resolved)
            .is_some_and(|resolved| resolved.starts_with(&agent_dir));
        ensure!(
            !inside_agent,
            "Vanora's own data directory cannot be a working directory"
        );
    }
    Ok(resolved)
}

fn expand_home(raw: &str) -> Result<PathBuf> {
    let path = Path::new(raw);
    if let Ok(relative) = path.strip_prefix("~") {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .filter(|home| !home.is_empty())
            .map(PathBuf::from)
            .context("cannot expand `~`: the home directory is unknown")?;
        return Ok(if relative.as_os_str().is_empty() {
            home
        } else {
            home.join(relative)
        });
    }
    ensure!(path.is_absolute(), "use an absolute path or start with ~/");
    Ok(path.to_path_buf())
}

fn valid_variable_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        && !name
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(dir: &Path) -> ProjectStore {
        let config_dir = dir.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        ProjectStore::new(config_dir)
    }

    fn project(id: &str, name: &str, directories: &[&Path]) -> Project {
        Project {
            id: id.to_owned(),
            name: name.to_owned(),
            directories: directories
                .iter()
                .map(|path| Path::to_path_buf(path))
                .collect(),
            variables: Vec::new(),
        }
    }

    #[test]
    fn registry_round_trips_projects() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = store(dir.path());
        let first = dir.path().join("backend");
        let second = dir.path().join("frontend");
        for path in [&first, &second] {
            std::fs::create_dir_all(path)?;
        }
        let work = store.lock()?;
        work.replace(vec![project("p1", "work", &[&first, &second])])?;
        drop(work);
        let listed = store.list()?;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "work");
        assert_eq!(listed[0].directories, vec![first, second]);
        Ok(())
    }

    #[test]
    fn a_missing_file_lists_nothing_and_edits_create_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = store(dir.path());
        assert!(store.list()?.is_empty());
        let workspace = dir.path().join("only");
        std::fs::create_dir_all(&workspace)?;
        store.replace(vec![project("p1", "solo", &[&workspace])])?;
        assert_eq!(store.list()?.len(), 1);
        Ok(())
    }

    #[test]
    fn repeats_and_invalid_entries_are_refused() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = store(dir.path());
        let workspace = dir.path().join("backend");
        std::fs::create_dir_all(&workspace)?;
        let duplicate = vec![
            project("p1", "work", &[&workspace]),
            project("p1", "other", &[&workspace]),
        ];
        assert!(store.replace(duplicate).is_err());
        let empty = vec![project("p2", "empty", &[])];
        assert!(store.replace(empty).is_err());
        let mut variable = project("p3", "env", &[&workspace]);
        variable.variables.push(ProjectVariable {
            name: "BAD-NAME".to_owned(),
            value: "x".to_owned(),
            vault: false,
        });
        assert!(store.replace(vec![variable]).is_err());
        assert!(store.list()?.is_empty());
        Ok(())
    }

    #[test]
    fn canonical_directory_rejects_missing_relative_and_agent_paths() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        crate::runtime::set_agent_dir_override(Some(agent_dir.clone()));
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                crate::runtime::set_agent_dir_override(None);
            }
        }
        let _reset = Reset;
        let workspace = dir.path().join("work");
        std::fs::create_dir_all(&workspace)?;
        assert!(canonical_project_directory("work").is_err());
        assert!(canonical_project_directory(&workspace.join("absent").to_string_lossy()).is_err());
        assert!(canonical_project_directory(&agent_dir.to_string_lossy()).is_err());
        let resolved = canonical_project_directory(&workspace.to_string_lossy())?;
        assert_eq!(resolved, workspace.canonicalize()?);
        Ok(())
    }
}
