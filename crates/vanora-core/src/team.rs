//! Team mode: independent sessions that joined one team, with a file-backed mailbox and a shared
//! task board.
//!
//! Subagents share an in-memory manager; separate sessions need a transport that survives
//! process boundaries. A session is no team member until it joins: the reader joins with
//! `/team join`, and the agent joins the first time it messages another session or works the
//! shared task board. Each team keeps its own directory, `<data>/team/teams/<key>/`, where
//! `sessions/<id>.json` registers a member, `inboxes/<id>.jsonl` holds its mail and `tasks.json`
//! the shared board. A team is the workspace's unless the reader names one, so sessions in
//! unrelated projects never see each other, and a session that joined no team sees no team.
//!
//! A member's registration lives as long as the member: a heartbeat keeps it fresh, says whether
//! the session is working, and removes it when the session leaves or closes. A process that dies
//! without leaving drops out once its registration goes stale.

use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use fs2::FileExt;
use serde::{Deserialize, Serialize};

/// How long a registration stays listed without a refresh: a few missed heartbeats.
const SESSION_TTL_SECS: u64 = 120;

/// How often a member refreshes its registration.
const HEARTBEAT_SECS: u64 = 30;

/// Most characters of the first message a member's title keeps.
const TITLE_CHARS: usize = 60;

/// Whether a member is working on a run or waiting for its next one.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamSessionStatus {
    #[default]
    Idle,
    Working,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TeamSession {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// What the session is about while it has no name: the start of its first message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The directory the session works in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(default)]
    pub status: TeamSessionStatus,
    pub updated_at: u64,
}

impl TeamSession {
    /// How the session reads to a person: its name, else its title, else its short id.
    pub fn label(&self) -> String {
        self.name
            .as_deref()
            .or(self.title.as_deref())
            .map(str::to_owned)
            .unwrap_or_else(|| self.id.chars().take(8).collect())
    }
}

/// The directory every team lives under, beside the user's agent definitions.
pub(crate) fn base_dir(agent_user_dir: &Path) -> Option<PathBuf> {
    agent_user_dir.parent().map(|parent| parent.join("team"))
}

/// A team's name for the workspace at `workspace`: the directory's own name.
pub(crate) fn workspace_team_name(workspace: &Path) -> String {
    workspace
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "workspace".to_owned())
}

/// The directory of the team named `name`. The workspace's own team also carries a hash of the
/// workspace's path, so two checkouts with the same directory name stay apart; a team the reader
/// named is the same team from any workspace.
fn team_dir(base: &Path, name: &str, workspace: Option<&Path>) -> PathBuf {
    let mut key = slug(name);
    if let Some(workspace) = workspace {
        let path = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
        key.push_str(&format!(
            "-{:08x}",
            fnv1a(path.to_string_lossy().as_bytes()) as u32
        ));
    }
    base.join("teams").join(key)
}

/// `name` as a directory name: lowercase letters, digits and dashes.
fn slug(name: &str) -> String {
    let mut slug = String::new();
    for character in name.trim().chars().flat_map(char::to_lowercase) {
        if character.is_ascii_alphanumeric() {
            slug.push(character);
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
        if slug.len() >= 40 {
            break;
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        "team".to_owned()
    } else {
        slug.to_owned()
    }
}

/// FNV-1a, which is stable across processes, unlike the standard hasher.
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// The start of a first message, on one line, as a member's title.
pub(crate) fn title_from_message(text: &str) -> Option<String> {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        return None;
    }
    let mut title = line.chars().take(TITLE_CHARS).collect::<String>();
    if line.chars().count() > TITLE_CHARS {
        title.push('…');
    }
    Some(title)
}

/// One session's place in a team: whether it joined one, which, and its registration there.
///
/// The session owns it, and every handle on the session shares it: the agent loop marks the
/// member working, the tools join it, and a frontend reads the team through it. It knows the
/// session's workspace and name, which its registration carries.
#[derive(Clone, Default)]
pub struct TeamMembership(Arc<MembershipState>);

#[derive(Default)]
struct MembershipState {
    /// Where every team lives; without it the session cannot join one.
    base: Option<PathBuf>,
    workspace: PathBuf,
    name: Option<crate::SessionNameHandle>,
    member: Mutex<Option<Member>>,
}

/// A joined team and this session's registration in it.
struct Member {
    team: String,
    root: PathBuf,
    id: String,
    title: Option<String>,
    status: TeamSessionStatus,
    heartbeat: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Member {
    fn drop(&mut self) {
        if let Some(heartbeat) = self.heartbeat.take() {
            heartbeat.abort();
        }
        let _ = fs::remove_file(sessions_dir(&self.root).join(format!("{}.json", self.id)));
    }
}

impl TeamMembership {
    pub(crate) fn new(
        base: Option<PathBuf>,
        workspace: PathBuf,
        name: crate::SessionNameHandle,
    ) -> Self {
        Self(Arc::new(MembershipState {
            base,
            workspace,
            name: Some(name),
            member: Mutex::new(None),
        }))
    }

    /// A membership for a session in `workspace` with no name, with teams under `base`.
    #[cfg(test)]
    pub(crate) fn for_test(base: &Path, workspace: &Path) -> Self {
        Self(Arc::new(MembershipState {
            base: Some(base.to_path_buf()),
            workspace: workspace.to_path_buf(),
            name: None,
            member: Mutex::new(None),
        }))
    }

    fn member(&self) -> std::sync::MutexGuard<'_, Option<Member>> {
        self.0
            .member
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The team the session `id` belongs to, and its directory. A subagent's loop shares the
    /// configuration under its own id, and reads as in no team.
    pub(crate) fn current(&self, id: &str) -> Option<(String, PathBuf)> {
        self.member()
            .as_ref()
            .filter(|member| member.id == id)
            .map(|member| (member.team.clone(), member.root.clone()))
    }

    /// Join the team named `team`, or the workspace's team without a name, as the session `id`,
    /// leaving any team it was in. Returns the team's name and directory.
    pub(crate) fn join(&self, id: &str, team: Option<&str>) -> Result<(String, PathBuf)> {
        validate_id(id)?;
        let base = self
            .0
            .base
            .as_deref()
            .context("team mode has no data directory")?;
        let (team, root) = match team.map(str::trim).filter(|team| !team.is_empty()) {
            Some(name) => (name.to_owned(), team_dir(base, name, None)),
            None => {
                let name = workspace_team_name(&self.0.workspace);
                let root = team_dir(base, &name, Some(&self.0.workspace));
                (name, root)
            }
        };
        let mut member = self.member();
        if member
            .as_ref()
            .is_some_and(|member| member.id == id && member.root == root)
        {
            return Ok((team, root));
        }
        let title = member.as_ref().and_then(|member| member.title.clone());
        *member = Some(Member {
            team: team.clone(),
            root: root.clone(),
            id: id.to_owned(),
            title,
            status: TeamSessionStatus::Idle,
            heartbeat: None,
        });
        let record = self.record(member.as_ref().expect("joined just now"));
        write_registration(&root, &record)?;
        if let Some(joined) = member.as_mut() {
            joined.heartbeat = self.heartbeat();
        }
        Ok((team, root))
    }

    /// The team the session `id` is in, joining the workspace's team first when it is in none.
    pub(crate) fn ensure_joined(&self, id: &str) -> Result<PathBuf> {
        match self.current(id) {
            Some((_, root)) => Ok(root),
            None => self.join(id, None).map(|(_, root)| root),
        }
    }

    /// Leave the team, removing the registration. Returns the team left.
    pub(crate) fn leave(&self) -> Option<String> {
        self.member().take().map(|member| member.team.clone())
    }

    /// The directory a session in no team reads the workspace's team from, without joining it.
    pub(crate) fn workspace_root(&self) -> Option<PathBuf> {
        let base = self.0.base.as_deref()?;
        let name = workspace_team_name(&self.0.workspace);
        Some(team_dir(base, &name, Some(&self.0.workspace)))
    }

    /// Mark the member `id` working on a run that started from `messages`, until the returned
    /// guard drops; nothing while the session is in no team.
    pub(crate) fn begin_run(&self, id: &str, title: Option<String>) -> Option<TeamRun> {
        self.current(id)?;
        self.update(|member| {
            if member.title.is_none() {
                member.title = title;
            }
            member.status = TeamSessionStatus::Working;
        });
        Some(TeamRun(self.clone()))
    }

    /// Change the member's registration and write it at once.
    fn update(&self, change: impl FnOnce(&mut Member)) {
        let mut member = self.member();
        let Some(member) = member.as_mut() else {
            return;
        };
        change(member);
        let _ = write_registration(&member.root, &self.record(member));
    }

    /// What the member's registration says now.
    fn record(&self, member: &Member) -> TeamSession {
        TeamSession {
            id: member.id.clone(),
            name: self.0.name.as_ref().and_then(crate::SessionNameHandle::get),
            title: member.title.clone(),
            workspace: Some(self.0.workspace.display().to_string()),
            status: member.status,
            updated_at: now(),
        }
    }

    /// Refresh the registration for as long as the membership lasts, in the runtime the session
    /// runs in; without one, the runs refresh it.
    fn heartbeat(&self) -> Option<tokio::task::JoinHandle<()>> {
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        let state: Weak<MembershipState> = Arc::downgrade(&self.0);
        Some(runtime.spawn(async move {
            let every = Duration::from_secs(HEARTBEAT_SECS);
            let mut refresh = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
            loop {
                refresh.tick().await;
                let Some(state) = state.upgrade() else {
                    return;
                };
                TeamMembership(state).update(|_| {});
            }
        }))
    }
}

/// A member's run: the member reads as working until it drops.
pub(crate) struct TeamRun(TeamMembership);

impl Drop for TeamRun {
    fn drop(&mut self) {
        self.0
            .update(|member| member.status = TeamSessionStatus::Idle);
    }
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

/// Write `session`'s registration into the team at `root`, replacing the one before.
fn write_registration(root: &Path, session: &TeamSession) -> Result<()> {
    validate_id(&session.id)?;
    let directory = sessions_dir(root);
    fs::create_dir_all(&directory)
        .with_context(|| format!("create team sessions {}", directory.display()))?;
    let path = directory.join(format!("{}.json", session.id));
    let mut temporary = tempfile::NamedTempFile::new_in(&directory)
        .with_context(|| format!("create a registration in {}", directory.display()))?;
    serde_json::to_writer(temporary.as_file_mut(), session)
        .with_context(|| format!("write team session {}", temporary.path().display()))?;
    temporary
        .persist(&path)
        .with_context(|| format!("publish team session {}", path.display()))?;
    Ok(())
}

/// Register the session `id` under `name` in the team at `root`, idle and without a title.
#[cfg(test)]
pub(crate) fn register_named(root: &Path, id: &str, name: Option<&str>) -> Result<()> {
    write_registration(
        root,
        &TeamSession {
            id: id.to_owned(),
            name: name.map(str::to_owned),
            title: None,
            workspace: None,
            status: TeamSessionStatus::Idle,
            updated_at: now(),
        },
    )
}

/// Register the session `id` in the team at `root`, keeping the name it registered before.
#[cfg(test)]
pub(crate) fn register(root: &Path, id: &str) -> Result<()> {
    let name = fs::read(sessions_dir(root).join(format!("{id}.json")))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<TeamSession>(&bytes).ok())
        .and_then(|session| session.name);
    register_named(root, id, name.as_deref())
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

fn lock_inbox(root: &Path, id: &str) -> Result<File> {
    let directory = inboxes_dir(root);
    fs::create_dir_all(&directory)
        .with_context(|| format!("create team inboxes {}", directory.display()))?;
    let lock_path = directory.join(format!("{id}.lock"));
    let lock = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("open team inbox lock {}", lock_path.display()))?;
    lock.lock_exclusive()
        .with_context(|| format!("lock team inbox {}", lock_path.display()))?;
    Ok(lock)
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
    let _lock = lock_inbox(root, target)?;
    let path = inboxes_dir(root).join(format!("{target}.jsonl"));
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
    file.flush()
        .with_context(|| format!("flush team inbox {}", path.display()))?;
    Ok(())
}

pub(crate) fn drain(root: &Path, id: &str) -> Result<Vec<TeamMessage>> {
    validate_id(id)?;
    let _lock = lock_inbox(root, id)?;
    let path = inboxes_dir(root).join(format!("{id}.jsonl"));
    let contents = match fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("read team inbox {}", path.display()));
        }
    };
    let _ = fs::remove_file(&path);
    drop(_lock);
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
    fn only_a_registered_sessions_history_is_read() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = vanora_session::SessionStore::from_sessions_dir(directory.path().join("s"));
        let id = vanora_session::SessionId::new().to_string();
        let error = session_history(directory.path(), &store, &id, None).unwrap_err();
        assert!(format!("{error:#}").contains("not registered"), "{error:#}");
        register(directory.path(), &id)?;
        // Registered but never saved here: the read says where it looked.
        let error = session_history(directory.path(), &store, &id, None).unwrap_err();
        assert!(
            format!("{error:#}").contains("no conversation saved"),
            "{error:#}"
        );
        assert_ne!(
            conversation_revision(Some("a"), 1),
            conversation_revision(Some("b"), 1)
        );
        assert_ne!(
            conversation_revision(Some("a"), 1),
            conversation_revision(Some("a"), 2)
        );
        Ok(())
    }

    #[test]
    fn a_session_is_in_no_team_until_it_joins_and_never_lists_itself() -> Result<()> {
        let data = tempfile::tempdir()?;
        let base = data.path().join("team");
        let workspace = data.path().join("project");
        let lead = TeamMembership::for_test(&base, &workspace);
        let mate = TeamMembership::for_test(&base, &workspace);

        // A solo session sees no team, and registers nowhere.
        assert!(snapshot(&lead, "lead")?.team.is_none());
        assert!(snapshot(&lead, "lead")?.sessions.is_empty());
        assert!(!base.exists(), "nothing was written for a solo session");

        let (team, root) = lead.join("lead", None)?;
        assert_eq!(team, "project", "the workspace's team is named after it");
        mate.join("mate", None)?;
        let seen = snapshot(&lead, "lead")?;
        assert_eq!(seen.team.as_deref(), Some("project"));
        assert_eq!(
            seen.sessions
                .iter()
                .map(|session| session.id.as_str())
                .collect::<Vec<_>>(),
            ["mate"],
            "the team lists the other member, not the session reading it"
        );
        assert_eq!(seen.sessions[0].status, TeamSessionStatus::Idle);
        assert_eq!(
            seen.sessions[0].workspace.as_deref(),
            Some(workspace.display().to_string().as_str())
        );

        // A run marks the member working until it ends, with its first message as its title.
        let run = mate.begin_run("mate", title_from_message("Review   the\nparser"));
        assert!(run.is_some());
        let working = &snapshot(&lead, "lead")?.sessions[0];
        assert_eq!(working.status, TeamSessionStatus::Working);
        assert_eq!(working.label(), "Review the parser");
        drop(run);
        assert_eq!(
            snapshot(&lead, "lead")?.sessions[0].status,
            TeamSessionStatus::Idle
        );
        assert!(
            lead.begin_run("someone-else", None).is_none(),
            "a subagent's loop under another id is no member"
        );

        // Leaving removes the registration at once, rather than when it goes stale.
        assert_eq!(mate.leave().as_deref(), Some("project"));
        assert!(snapshot(&lead, "lead")?.sessions.is_empty());
        assert!(list(&root)?.iter().all(|session| session.id != "mate"));
        // Dropping the last handle on a membership leaves too.
        drop(lead);
        assert!(list(&root)?.is_empty());
        Ok(())
    }

    #[test]
    fn teams_are_scoped_to_a_workspace_unless_named() -> Result<()> {
        let data = tempfile::tempdir()?;
        let base = data.path().join("team");
        let here = TeamMembership::for_test(&base, &data.path().join("a").join("app"));
        let there = TeamMembership::for_test(&base, &data.path().join("b").join("app"));
        here.join("here", None)?;
        there.join("there", None)?;
        assert!(
            snapshot(&here, "here")?.sessions.is_empty(),
            "two checkouts that share a directory name are different teams"
        );

        here.join("here", Some("Release crew"))?;
        there.join("there", Some("Release crew"))?;
        let seen = snapshot(&here, "here")?;
        assert_eq!(seen.team.as_deref(), Some("Release crew"));
        assert_eq!(seen.sessions.len(), 1, "a named team spans workspaces");

        // Messages and tasks stay in the team they were sent in.
        send(
            &team_dir(&base, "Release crew", None),
            "here",
            "there",
            "hi",
            "steer",
        )?;
        assert_eq!(
            drain(&team_dir(&base, "Release crew", None), "there")?.len(),
            1
        );
        Ok(())
    }

    #[test]
    fn a_session_label_prefers_its_name_then_its_title_then_its_short_id() {
        let mut session = TeamSession {
            id: "b758e3d5-0000-4000-8000-000000000000".to_owned(),
            name: None,
            title: None,
            workspace: None,
            status: TeamSessionStatus::Idle,
            updated_at: 0,
        };
        assert_eq!(session.label(), "b758e3d5");
        session.title = title_from_message("Fix the flaky retry test");
        assert_eq!(session.label(), "Fix the flaky retry test");
        session.name = Some("Retry fixer".to_owned());
        assert_eq!(session.label(), "Retry fixer");
        assert_eq!(
            title_from_message(&"x".repeat(80)).map(|title| title.chars().count()),
            Some(TITLE_CHARS + 1),
            "a long first message is cut with an ellipsis"
        );
        assert_eq!(title_from_message("  \n "), None);
    }

    #[test]
    fn unknown_session_is_refused() -> Result<()> {
        let directory = tempfile::tempdir()?;
        register(directory.path(), "session-a")?;
        assert!(send(directory.path(), "session-a", "missing", "hello", "steer").is_err());
        Ok(())
    }

    #[test]
    fn stale_task_lock_from_old_timestamp_or_dead_pid_is_recovered() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let lock_path = directory.path().join("tasks.lock");
        // Write an old timestamp lock file simulating a crashed holder.
        fs::write(&lock_path, "999999:1\n")?;
        let task = create_task(directory.path(), "lead", "recovered", "", &[])?;
        assert_eq!(task.title, "recovered");
        assert!(!lock_path.exists());
        Ok(())
    }

    #[tokio::test]
    async fn async_task_lock_waits_without_blocking_runtime_and_concurrent_mailbox_loses_no_messages()
    -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().to_path_buf();

        // Hold the lock on this task, release it from a spawned task on the same
        // single-threaded Tokio runtime, and verify `acquire_async` yields cleanly.
        let held = TaskLock::try_acquire(&root)?.expect("initial lock");
        let releaser = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            drop(held);
        });
        let acquired = TaskLock::acquire_async(&root).await?;
        drop(acquired);
        releaser.await?;

        // Concurrent send + drain must never lose a message.
        register(&root, "sender")?;
        register(&root, "receiver")?;
        let send_root = root.clone();
        let sender = std::thread::spawn(move || -> Result<()> {
            for index in 0..40 {
                send(
                    &send_root,
                    "sender",
                    "receiver",
                    &format!("msg-{index}"),
                    "follow_up",
                )?;
            }
            Ok(())
        });
        let mut received = Vec::new();
        for _ in 0..200 {
            received.extend(drain(&root, "receiver")?);
            if received.len() == 40 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        sender.join().expect("sender thread")?;
        received.extend(drain(&root, "receiver")?);
        assert_eq!(received.len(), 40);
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
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TeamSnapshot {
    /// The team the session belongs to; `None` while it joined none, when the rest is empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
    /// The ID the session reading the team is a member under, which the board names its tasks'
    /// owners by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member: Option<String>,
    /// The team's other members: the session reading the team is left out.
    pub sessions: Vec<TeamSession>,
    /// The team's shared task board, every task on it.
    pub tasks: Vec<TeamTask>,
}

/// The team the session `id` belongs to through `membership`, as a frontend shows it: the other
/// members and the board. A session in no team reads as no team at all.
pub(crate) fn snapshot(membership: &TeamMembership, id: &str) -> Result<TeamSnapshot> {
    let Some((team, root)) = membership.current(id) else {
        return Ok(TeamSnapshot::default());
    };
    Ok(TeamSnapshot {
        team: Some(team),
        member: Some(id.to_owned()),
        sessions: list(&root)?
            .into_iter()
            .filter(|session| session.id != id)
            .collect(),
        tasks: list_tasks(&root)?,
    })
}

/// Most session entries a team session's history reads from the end of its conversation.
const TEAM_HISTORY_ENTRIES: usize = 160;

/// Most bytes of session entries a team session's history reads.
const TEAM_HISTORY_BYTES: usize = 2 * 1024 * 1024;

/// What a team session did, read from the conversation it saved: its latest messages as a
/// history, the way a subagent's is kept.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamSessionHistory {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Moves whenever the session's conversation does. Pass it back as `known` to receive no
    /// entries while nothing changed.
    pub revision: u64,
    /// Messages on the session's active branch, the ones before the history included.
    pub message_count: usize,
    /// The conversation has not moved since `known`, so `entries` is empty.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unchanged: bool,
    /// Whether earlier parts of the conversation were left out.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub earlier: bool,
    pub entries: Vec<crate::SubagentHistoryEntry>,
}

/// What the registered team session `id` did, read from its saved conversation in `store`.
pub(crate) fn session_history(
    root: &Path,
    store: &vanora_session::SessionStore,
    id: &str,
    known: Option<u64>,
) -> Result<TeamSessionHistory> {
    validate_id(id)?;
    // Only a registered member is read; the store also holds every other saved session.
    let member = list(root)?
        .into_iter()
        .find(|session| session.id == id)
        .with_context(|| format!("team session {id:?} is not registered"))?;
    let session_id = id
        .parse::<vanora_session::SessionId>()
        .with_context(|| format!("team session {id:?} has no saved conversation"))?;
    let reader = crate::session_read::SessionReadHandle {
        source: crate::session_read::SessionReadSource::Persistent {
            store: store.clone(),
            id: session_id,
        },
        working_directory: PathBuf::new(),
        compaction_active: Default::default(),
        image_auto_resize: crate::ImageAutoResizeHandle::new(false, None),
    };
    let (snapshot, older) = reader
        .load_recent_active(
            std::num::NonZeroUsize::new(TEAM_HISTORY_ENTRIES).expect("a positive entry count"),
            TEAM_HISTORY_BYTES,
        )
        .with_context(|| {
            format!("team session {id:?} has no conversation saved in this host's session store")
        })?;
    let revision = conversation_revision(snapshot.active_leaf.as_deref(), snapshot.message_count);
    let mut history = TeamSessionHistory {
        session_id: id.to_owned(),
        name: member.name.or(snapshot.session_name.clone()),
        revision,
        message_count: snapshot.message_count,
        unchanged: known == Some(revision),
        earlier: older.is_some(),
        entries: Vec::new(),
    };
    if !history.unchanged {
        let messages = crate::session_rpc::pi_agent_messages(snapshot.messages)?;
        let recorded = crate::subagent_history::history_from_messages(&messages);
        history.earlier |= recorded.dropped() > 0;
        history.entries = recorded.entries();
    }
    Ok(history)
}

/// A number that changes whenever the conversation does: every saved entry moves the active
/// leaf, and a switch to another branch does too.
fn conversation_revision(active_leaf: Option<&str>, message_count: usize) -> u64 {
    // FNV-1a, which is stable across processes, unlike the standard hasher.
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in active_leaf
        .unwrap_or_default()
        .bytes()
        .chain((message_count as u64).to_le_bytes())
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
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

/// Age after which an abandoned `tasks.lock` file is considered stale even if
/// its creator PID cannot be verified.
const TASK_LOCK_STALE_SECS: u64 = 30;
const TASK_LOCK_RETRY_MS: u64 = 20;
const TASK_LOCK_MAX_ATTEMPTS: usize = 100;

static STALE_LOCK_SEQ: AtomicU64 = AtomicU64::new(1);

struct TaskLock {
    path: PathBuf,
}

impl TaskLock {
    fn try_acquire(root: &Path) -> Result<Option<Self>> {
        fs::create_dir_all(root)
            .with_context(|| format!("create team directory {}", root.display()))?;
        let path = root.join("tasks.lock");
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                let _ = writeln!(file, "{}:{}", std::process::id(), now());
                let _ = file.flush();
                Ok(Some(Self { path }))
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if try_reclaim_stale_task_lock(&path) {
                    return match OpenOptions::new().write(true).create_new(true).open(&path) {
                        Ok(mut file) => {
                            let _ = writeln!(file, "{}:{}", std::process::id(), now());
                            let _ = file.flush();
                            Ok(Some(Self { path }))
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(None),
                        Err(err) => {
                            Err(err).with_context(|| format!("lock team tasks {}", path.display()))
                        }
                    };
                }
                Ok(None)
            }
            Err(error) => Err(error).with_context(|| format!("lock team tasks {}", path.display())),
        }
    }

    async fn acquire_async(root: &Path) -> Result<Self> {
        let path = root.join("tasks.lock");
        for _ in 0..TASK_LOCK_MAX_ATTEMPTS {
            if let Some(lock) = Self::try_acquire(root)? {
                return Ok(lock);
            }
            tokio::time::sleep(Duration::from_millis(TASK_LOCK_RETRY_MS)).await;
        }
        bail!("timed out locking team tasks at {}", path.display())
    }

    fn acquire(root: &Path) -> Result<Self> {
        if let Some(lock) = Self::try_acquire(root)? {
            return Ok(lock);
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current()
            && handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
        {
            return tokio::task::block_in_place(|| handle.block_on(Self::acquire_async(root)));
        }
        let path = root.join("tasks.lock");
        let deadline = std::time::Instant::now()
            + Duration::from_millis(TASK_LOCK_RETRY_MS * TASK_LOCK_MAX_ATTEMPTS as u64);
        while std::time::Instant::now() < deadline {
            if let Some(lock) = Self::try_acquire(root)? {
                return Ok(lock);
            }
            std::thread::yield_now();
        }
        bail!("timed out locking team tasks at {}", path.display())
    }
}

fn try_reclaim_stale_task_lock(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    let expired_by_mtime = metadata
        .modified()
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age >= Duration::from_secs(TASK_LOCK_STALE_SECS));
    let expired_by_owner = if expired_by_mtime {
        true
    } else {
        fs::read_to_string(path)
            .ok()
            .filter(|contents| contents.ends_with('\n'))
            .is_some_and(|contents| {
                let mut parts = contents.trim().split(':');
                let pid = parts.next().and_then(|value| value.parse::<u32>().ok());
                let created_at = parts.next().and_then(|value| value.parse::<u64>().ok());
                let old_timestamp =
                    created_at.is_some_and(|ts| now().saturating_sub(ts) >= TASK_LOCK_STALE_SECS);
                old_timestamp || pid.is_some_and(process_is_dead)
            })
    };
    if !expired_by_owner {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    let seq = STALE_LOCK_SEQ.fetch_add(1, Ordering::Relaxed);
    let reclaimed = parent.join(format!("tasks.lock.stale.{}.{seq}", std::process::id()));
    match fs::rename(path, &reclaimed) {
        Ok(()) => {
            let _ = fs::remove_file(&reclaimed);
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

fn process_is_dead(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let Ok(raw) = i32::try_from(pid) else {
            return false;
        };
        let Some(pid) = rustix::process::Pid::from_raw(raw) else {
            return false;
        };
        matches!(
            rustix::process::test_kill_process(pid),
            Err(rustix::io::Errno::SRCH)
        )
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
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
    let mut temporary = tempfile::NamedTempFile::new_in(root)
        .with_context(|| format!("create team tasks temp file in {}", root.display()))?;
    serde_json::to_writer(temporary.as_file_mut(), store)
        .with_context(|| format!("write team tasks {}", temporary.path().display()))?;
    temporary.persist(&path).context("publish team tasks")?;
    Ok(())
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
