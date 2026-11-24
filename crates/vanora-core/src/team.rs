//! File-backed mailbox for independent local sessions.
//!
//! Subagents share an in-memory manager; separate sessions need a transport
//! that survives process boundaries. Each session registers under
//! `<data>/team/sessions/<id>.json` and receives messages from
//! `<data>/team/inboxes/<id>.jsonl`.

use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

const SESSION_TTL_SECS: u64 = 300;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TeamSession {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub updated_at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct TeamMessage {
    pub from: String,
    pub text: String,
    #[serde(default = "default_mode")]
    pub mode: String,
}

fn default_mode() -> String {
    "follow_up".to_owned()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn validate_id(id: &str) -> Result<()> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        bail!("invalid team session id {id:?}");
    }
    Ok(())
}

fn sessions_dir(root: &Path) -> PathBuf {
    root.join("sessions")
}

fn inboxes_dir(root: &Path) -> PathBuf {
    root.join("inboxes")
}

pub(crate) fn register(root: &Path, id: &str) -> Result<()> {
    validate_id(id)?;
    let name = fs::read(sessions_dir(root).join(format!("{id}.json")))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<TeamSession>(&bytes).ok())
        .and_then(|session| session.name);
    register_named(root, id, name.as_deref())
}

pub(crate) struct SessionHeartbeat(tokio::task::JoinHandle<()>);

impl Drop for SessionHeartbeat {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) fn begin_session_run(root: &Path, id: &str) -> SessionHeartbeat {
    let _ = register(root, id);
    let root = root.to_path_buf();
    let id = id.to_owned();
    SessionHeartbeat(tokio::spawn(async move {
        let refresh_every = Duration::from_secs(SESSION_TTL_SECS / 3);
        let mut refresh =
            tokio::time::interval_at(tokio::time::Instant::now() + refresh_every, refresh_every);
        loop {
            refresh.tick().await;
            let _ = register(&root, &id);
        }
    }))
}

pub(crate) fn register_named(root: &Path, id: &str, name: Option<&str>) -> Result<()> {
    validate_id(id)?;
    let directory = sessions_dir(root);
    fs::create_dir_all(&directory)
        .with_context(|| format!("create team sessions {}", directory.display()))?;
    let path = directory.join(format!("{id}.json"));
    let mut temporary = tempfile::NamedTempFile::new_in(&directory)
        .with_context(|| format!("create a registration in {}", directory.display()))?;
    let session = TeamSession {
        id: id.to_owned(),
        name: name.map(str::to_owned),
        updated_at: now(),
    };
    serde_json::to_writer(temporary.as_file_mut(), &session)
        .with_context(|| format!("write team session {}", temporary.path().display()))?;
    temporary
        .persist(&path)
        .with_context(|| format!("publish team session {}", path.display()))?;
    Ok(())
}

pub(crate) fn list(root: &Path) -> Result<Vec<TeamSession>> {
    let directory = sessions_dir(root);
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("list team sessions {}", directory.display()));
        }
    };
    let cutoff = now().saturating_sub(SESSION_TTL_SECS);
    let mut sessions = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let Ok(session) = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<TeamSession>(&bytes).ok())
            .ok_or(())
        else {
            continue;
        };
        if session.updated_at < cutoff {
            let _ = fs::remove_file(&path);
            continue;
        }
        sessions.push(session);
    }
    sessions.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(sessions)
}

pub(crate) fn send(root: &Path, from: &str, target: &str, text: &str, mode: &str) -> Result<()> {
    let target = target.trim();
    if target.is_empty() {
        bail!("team message requires a session ID or name");
    }
    let known = list(root)?;
    let session = if let Some(session) = known.iter().find(|session| session.id == target) {
        session
    } else {
        let mut matching_names = known
            .iter()
            .filter(|session| session.name.as_deref() == Some(target));
        let session = matching_names
            .next()
            .with_context(|| format!("team session {target:?} is not registered"))?;
        if matching_names.next().is_some() {
            bail!("team session name {target:?} is ambiguous");
        }
        session
    };
    let target = &session.id;
    validate_id(target)?;
    let directory = inboxes_dir(root);
    fs::create_dir_all(&directory)
        .with_context(|| format!("create team inboxes {}", directory.display()))?;
    let path = directory.join(format!("{target}.jsonl"));
    let message = TeamMessage {
        from: from.to_owned(),
        text: text.to_owned(),
        mode: mode.to_owned(),
    };
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("open team inbox {}", path.display()))?;
    writeln!(file, "{}", serde_json::to_string(&message)?)
        .with_context(|| format!("append team inbox {}", path.display()))?;
    Ok(())
}

pub(crate) fn drain(root: &Path, id: &str) -> Result<Vec<TeamMessage>> {
    validate_id(id)?;
    let path = inboxes_dir(root).join(format!("{id}.jsonl"));
    let claimed = inboxes_dir(root).join(format!("{id}.jsonl.claimed"));
    match fs::rename(&path, &claimed) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("claim team inbox {}", path.display()));
        }
    }
    let contents = fs::read_to_string(&claimed)
        .with_context(|| format!("read team inbox {}", claimed.display()))?;
    let _ = fs::remove_file(&claimed);
    let mut messages = Vec::new();
    for line in contents.lines().filter(|line| !line.trim().is_empty()) {
        if let Ok(message) = serde_json::from_str::<TeamMessage>(line) {
            messages.push(message);
        }
    }
    Ok(messages)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_list_send_and_drain() -> Result<()> {
        let directory = tempfile::tempdir()?;
        register(directory.path(), "session-a")?;
        register_named(directory.path(), "session-b", Some("Code reviewer"))?;
        register(directory.path(), "session-b")?;
        let sessions = list(directory.path())?;
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[1].name.as_deref(), Some("Code reviewer"));
        send(
            directory.path(),
            "session-a",
            "Code reviewer",
            "hello",
            "follow_up",
        )?;
        let messages = drain(directory.path(), "session-b")?;
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].from, "session-a");
        assert_eq!(messages[0].text, "hello");
        assert_eq!(messages[0].mode, "follow_up");
        assert!(drain(directory.path(), "session-b")?.is_empty());
        Ok(())
    }

    #[test]
    fn tasks_are_created_claimed_and_dependency_gated() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let first = create_task(directory.path(), "lead", "first", "", &[])?;
        let second = create_task(
            directory.path(),
            "lead",
            "second",
            "",
            std::slice::from_ref(&first.id),
        )?;
        assert!(claim_task(directory.path(), &second.id, "worker").is_err());
        update_task(
            directory.path(),
            &first.id,
            Some("completed"),
            None,
            None,
            None,
        )?;
        assert_eq!(
            claim_task(directory.path(), &second.id, "worker")?
                .owner
                .as_deref(),
            Some("worker")
        );
        assert_eq!(list_tasks(directory.path())?.len(), 2);
        Ok(())
    }

    #[test]
    fn unknown_session_is_refused() -> Result<()> {
        let directory = tempfile::tempdir()?;
        register(directory.path(), "session-a")?;
        assert!(send(directory.path(), "session-a", "missing", "hello", "steer").is_err());
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TeamTask {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub details: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    pub created_by: String,
    pub updated_at: u64,
}

/// The team sessions and task list presented by a frontend.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TeamSnapshot {
    pub sessions: Vec<TeamSession>,
    pub tasks: Vec<TeamTask>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct TaskStore {
    next_id: u64,
    #[serde(default)]
    tasks: Vec<TeamTask>,
}

pub(crate) const TASK_STATUSES: &[&str] = &["pending", "in_progress", "completed", "blocked"];

fn tasks_path(root: &Path) -> PathBuf {
    root.join("tasks.json")
}

struct TaskLock {
    path: PathBuf,
}

impl TaskLock {
    fn acquire(root: &Path) -> Result<Self> {
        fs::create_dir_all(root)
            .with_context(|| format!("create team directory {}", root.display()))?;
        let path = root.join("tasks.lock");
        for _ in 0..100 {
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(_) => return Ok(Self { path }),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("lock team tasks {}", path.display()));
                }
            }
        }
        bail!("timed out locking team tasks at {}", path.display())
    }
}

impl Drop for TaskLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn read_tasks(root: &Path) -> Result<TaskStore> {
    match fs::read(tasks_path(root)) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("parse team tasks"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(TaskStore::default()),
        Err(error) => Err(error).context("read team tasks"),
    }
}

fn write_tasks(root: &Path, store: &TaskStore) -> Result<()> {
    let path = tasks_path(root);
    let temporary = root.join("tasks.json.tmp");
    fs::write(&temporary, serde_json::to_vec(store)?)
        .with_context(|| format!("write team tasks {}", temporary.display()))?;
    fs::rename(&temporary, &path).context("publish team tasks")
}

pub(crate) fn create_task(
    root: &Path,
    creator: &str,
    title: &str,
    details: &str,
    depends_on: &[String],
) -> Result<TeamTask> {
    if title.trim().is_empty() {
        bail!("team task title must not be empty");
    }
    let _lock = TaskLock::acquire(root)?;
    let mut store = read_tasks(root)?;
    store.next_id = store.next_id.saturating_add(1);
    let task = TeamTask {
        id: format!("team-{}", store.next_id),
        title: title.trim().to_owned(),
        details: details.to_owned(),
        status: "pending".to_owned(),
        owner: None,
        depends_on: depends_on.to_vec(),
        created_by: creator.to_owned(),
        updated_at: now(),
    };
    store.tasks.push(task.clone());
    write_tasks(root, &store)?;
    Ok(task)
}

pub(crate) fn update_task(
    root: &Path,
    id: &str,
    status: Option<&str>,
    owner: Option<&str>,
    title: Option<&str>,
    details: Option<&str>,
) -> Result<TeamTask> {
    if let Some(status) = status
        && !TASK_STATUSES.contains(&status)
    {
        bail!("unknown team task status {status:?}");
    }
    let _lock = TaskLock::acquire(root)?;
    let mut store = read_tasks(root)?;
    let task = store
        .tasks
        .iter_mut()
        .find(|task| task.id == id)
        .with_context(|| format!("team task {id:?} was not found"))?;
    if let Some(status) = status {
        task.status = status.to_owned();
    }
    if let Some(owner) = owner {
        task.owner = Some(owner.to_owned());
    }
    if let Some(title) = title {
        task.title = title.to_owned();
    }
    if let Some(details) = details {
        task.details = details.to_owned();
    }
    task.updated_at = now();
    let task = task.clone();
    write_tasks(root, &store)?;
    Ok(task)
}

pub(crate) fn claim_task(root: &Path, id: &str, owner: &str) -> Result<TeamTask> {
    let _lock = TaskLock::acquire(root)?;
    let mut store = read_tasks(root)?;
    let completed = store
        .tasks
        .iter()
        .filter(|task| task.status == "completed")
        .map(|task| task.id.clone())
        .collect::<std::collections::HashSet<_>>();
    let task = store
        .tasks
        .iter_mut()
        .find(|task| task.id == id)
        .with_context(|| format!("team task {id:?} was not found"))?;
    if task.owner.is_some() {
        bail!("team task {id:?} is already owned by {:?}", task.owner);
    }
    if task.status != "pending" {
        bail!("team task {id:?} is {:?}, not pending", task.status);
    }
    if let Some(dependency) = task
        .depends_on
        .iter()
        .find(|dependency| !completed.contains(*dependency))
    {
        bail!("team task {id:?} is blocked by {dependency:?}");
    }
    task.owner = Some(owner.to_owned());
    task.status = "in_progress".to_owned();
    task.updated_at = now();
    let task = task.clone();
    write_tasks(root, &store)?;
    Ok(task)
}

pub(crate) fn list_tasks(root: &Path) -> Result<Vec<TeamTask>> {
    let _lock = TaskLock::acquire(root)?;
    Ok(read_tasks(root)?.tasks)
}
