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
    sync::{Arc, Mutex, Weak},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use fs2::FileExt;
use serde::{Deserialize, Serialize};

/// How long a registration stays listed without a refresh: a few missed heartbeats.
const SESSION_TTL_SECS: u64 = 120;

/// How often a member refreshes its registration.
const HEARTBEAT_SECS: u64 = 30;

/// How often an idle member checks its mailbox for incoming messages.
const INBOX_POLL_MS: u64 = 100;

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

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredTeamSession {
    #[serde(flatten)]
    session: TeamSession,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pid: Option<u32>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    restricted_desktop: bool,
}

/// The directory every team lives under, beside the user's agent definitions.
pub(crate) fn base_dir(agent_user_dir: &Path) -> Option<PathBuf> {
    agent_user_dir.parent().map(|parent| parent.join("team"))
}

/// A team's name for the workspace at `workspace`: the repository name when
/// inside a Git checkout or linked worktree, otherwise the directory's own name.
pub(crate) fn workspace_team_name(workspace: &Path) -> String {
    if let Some((name, _)) = git_workspace_team_identity(workspace) {
        return name;
    }
    directory_team_name(workspace)
}

/// The directory of the team named `name`. The workspace's own team carries a
/// hash of its Git common directory (so linked worktrees of the same repository
/// join the same default team, while distinct clones stay apart) or, outside
/// Git, its canonical workspace path. A team the reader named is the same team
/// from any workspace.
fn team_dir(base: &Path, name: &str, workspace: Option<&Path>) -> PathBuf {
    let mut key = slug(name);
    if let Some(workspace) = workspace {
        let scope = git_workspace_team_identity(workspace)
            .map(|(_, common_dir)| common_dir)
            .unwrap_or_else(|| {
                fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf())
            });
        key.push_str(&format!(
            "-{:08x}",
            fnv1a(scope.to_string_lossy().as_bytes()) as u32
        ));
    }
    base.join("teams").join(key)
}

fn directory_team_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "workspace".to_owned())
}

/// Resolve `(team_name, git_common_dir)` when `workspace` lies inside a Git
/// checkout or linked worktree, purely from Git metadata on disk.
fn git_workspace_team_identity(workspace: &Path) -> Option<(String, PathBuf)> {
    let start = fs::canonicalize(workspace).ok()?;
    let mut cursor = Some(start.as_path());
    while let Some(dir) = cursor {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            let common_dir = fs::canonicalize(&dot_git).unwrap_or(dot_git);
            return Some((directory_team_name(dir), common_dir));
        }
        if dot_git.is_file() {
            let content = fs::read_to_string(&dot_git).ok()?;
            let raw_gitdir = content
                .lines()
                .next()?
                .trim()
                .strip_prefix("gitdir:")?
                .trim();
            if raw_gitdir.is_empty() {
                return None;
            }
            let gitdir_path = Path::new(raw_gitdir);
            let resolved_gitdir = if gitdir_path.is_absolute() {
                gitdir_path.to_path_buf()
            } else {
                dir.join(gitdir_path)
            };
            let git_dir = fs::canonicalize(&resolved_gitdir).unwrap_or(resolved_gitdir);
            let commondir_file = git_dir.join("commondir");
            let common_dir = if let Ok(raw_common) = fs::read_to_string(&commondir_file)
                && let Some(first_line) = raw_common.lines().next().map(str::trim)
                && !first_line.is_empty()
            {
                let common_path = Path::new(first_line);
                let resolved_common = if common_path.is_absolute() {
                    common_path.to_path_buf()
                } else {
                    git_dir.join(common_path)
                };
                fs::canonicalize(&resolved_common).unwrap_or(resolved_common)
            } else {
                git_dir
            };
            let name = if common_dir.file_name() == Some(std::ffi::OsStr::new(".git"))
                && let Some(repo_root) = common_dir.parent()
            {
                directory_team_name(repo_root)
            } else {
                common_dir
                    .file_name()
                    .and_then(|leaf| leaf.to_str())
                    .map(|leaf| leaf.strip_suffix(".git").unwrap_or(leaf))
                    .filter(|leaf| !leaf.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| directory_team_name(dir))
            };
            return Some((name, common_dir));
        }
        cursor = dir.parent();
    }
    None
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
    name: Option<crate::runtime::SessionNameHandle>,
    queue: Option<crate::runtime::AgentQueueHandle>,
    computer_use: Option<crate::runtime::ComputerUseControl>,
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
        // Only take the registration and its tasks away while they still
        // name this process: another live process can represent the same
        // session id in this team, and deleting its registration or releasing
        // its tasks would corrupt its standing on the board.
        if member_registration_is_ours(&self.root, &self.id) {
            let _ = fs::remove_file(sessions_dir(&self.root).join(format!("{}.json", self.id)));
            let _ = release_member_tasks(&self.root, &self.id);
        }
    }
}

/// Whether the session's registration on this team board still belongs to this
/// process, or no longer exists. A record naming another process, or one that
/// fails to decode, is left alone: protecting a live peer outweighs cleaning
/// up an unreadable file.
fn member_registration_is_ours(root: &Path, id: &str) -> bool {
    let Ok(bytes) = fs::read(sessions_dir(root).join(format!("{id}.json"))) else {
        return true;
    };
    match serde_json::from_slice::<StoredTeamSession>(&bytes) {
        Ok(stored) => stored.pid == Some(std::process::id()),
        Err(_) => false,
    }
}

impl TeamMembership {
    pub(crate) fn new(
        base: Option<PathBuf>,
        workspace: PathBuf,
        name: crate::runtime::SessionNameHandle,
        queue: crate::runtime::AgentQueueHandle,
        computer_use: Option<crate::runtime::ComputerUseControl>,
    ) -> Self {
        Self(Arc::new(MembershipState {
            base,
            workspace,
            name: Some(name),
            queue: Some(queue),
            computer_use,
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
            queue: None,
            computer_use: None,
            member: Mutex::new(None),
        }))
    }

    /// A test membership attached to a session queue so idle inbox wakeups can be verified.
    #[cfg(test)]
    pub(crate) fn for_test_with_queue(
        base: &Path,
        workspace: &Path,
        queue: crate::runtime::AgentQueueHandle,
    ) -> Self {
        Self(Arc::new(MembershipState {
            base: Some(base.to_path_buf()),
            workspace: workspace.to_path_buf(),
            name: None,
            queue: Some(queue),
            computer_use: None,
            member: Mutex::new(None),
        }))
    }

    pub(crate) fn is_desktop_restricted(&self) -> bool {
        self.0
            .computer_use
            .as_ref()
            .is_some_and(|control| !control.is_available())
    }

    pub(crate) fn disable_desktop_if_restricted(&self) {
        if let Some(control) = self.0.computer_use.as_ref() {
            control.disable_for_shared_session();
        }
    }

    /// Resolve a team target (session ID or unique member name) in this session's
    /// active team or workspace default team to a persisted `SessionId`.
    pub fn resolve_target_session_id(
        &self,
        session_id: &str,
        target: &str,
    ) -> Option<crate::runtime::storage::transcript::SessionId> {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(id) = trimmed.parse::<crate::runtime::storage::transcript::SessionId>() {
            return Some(id);
        }
        let root = self
            .current(session_id)
            .map(|(_, root)| root)
            .or_else(|| self.workspace_root())?;
        let known = list(&root).ok()?;
        let mut matching = known
            .iter()
            .filter(|session| session.id == trimmed || session.name.as_deref() == Some(trimmed));
        let first = matching.next()?;
        if first.id != trimmed && matching.next().is_some() {
            return None;
        }
        first
            .id
            .parse::<crate::runtime::storage::transcript::SessionId>()
            .ok()
    }

    fn member(&self) -> std::sync::MutexGuard<'_, Option<Member>> {
        self.0
            .member
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether this session is currently joined to any team.
    pub(crate) fn is_joined(&self) -> bool {
        self.member().is_some()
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
        let previous = {
            let mut member = self.member();
            if let Some(joined) = member
                .as_ref()
                .filter(|member| member.id == id && member.root == root)
            {
                if self.is_desktop_restricted() {
                    let record = self.record(joined);
                    let _ = write_registration(&root, &record, Some(std::process::id()), true);
                }
                return Ok((team, root));
            }
            let title = member.as_ref().and_then(|member| member.title.clone());
            let previous = member.replace(Member {
                team: team.clone(),
                root: root.clone(),
                id: id.to_owned(),
                title,
                status: TeamSessionStatus::Idle,
                heartbeat: None,
            });
            let record = self.record(member.as_ref().expect("joined just now"));
            if let Err(error) = write_registration(
                &root,
                &record,
                Some(std::process::id()),
                self.is_desktop_restricted(),
            ) {
                *member = previous;
                return Err(error);
            }
            if let Some(joined) = member.as_mut() {
                joined.heartbeat = self.heartbeat();
            }
            previous
        };
        drop(previous);
        Ok((team, root))
    }

    /// The team the session `id` is in, joining the workspace's team first when it is in none.
    pub(crate) fn ensure_joined(&self, id: &str) -> Result<PathBuf> {
        match self.current(id) {
            Some((_, root)) => {
                if self.is_desktop_restricted() {
                    self.update(|_| {});
                }
                Ok(root)
            }
            None => self.join(id, None).map(|(_, root)| root),
        }
    }

    /// Leave the team, removing the registration and releasing any in-progress tasks. Returns
    /// the team left.
    pub(crate) fn leave(&self) -> Option<String> {
        let removed = self.member().take();
        let team = removed.as_ref().map(|member| member.team.clone());
        drop(removed);
        team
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
        if member.heartbeat.is_none() {
            member.heartbeat = self.heartbeat();
        }
        let _ = write_registration(
            &member.root,
            &self.record(member),
            Some(std::process::id()),
            self.is_desktop_restricted(),
        );
    }

    /// What the member's registration says now.
    fn record(&self, member: &Member) -> TeamSession {
        TeamSession {
            id: member.id.clone(),
            name: self
                .0
                .name
                .as_ref()
                .and_then(crate::runtime::SessionNameHandle::get),
            title: member.title.clone(),
            workspace: Some(self.0.workspace.display().to_string()),
            status: member.status,
            updated_at: now(),
        }
    }

    /// Refresh the registration and wake an idle member when mail arrives, in the runtime the
    /// session runs in; without one, the runs refresh it.
    fn heartbeat(&self) -> Option<tokio::task::JoinHandle<()>> {
        let runtime = tokio::runtime::Handle::try_current().ok().or_else(|| {
            self.0
                .queue
                .as_ref()
                .and_then(crate::runtime::AgentQueueHandle::runtime_handle)
        })?;
        let state: Weak<MembershipState> = Arc::downgrade(&self.0);
        Some(runtime.spawn(async move {
            let poll_every = Duration::from_millis(INBOX_POLL_MS);
            let heartbeat_every = Duration::from_secs(HEARTBEAT_SECS);
            let mut tick =
                tokio::time::interval_at(tokio::time::Instant::now() + poll_every, poll_every);
            let mut last_heartbeat = tokio::time::Instant::now();
            loop {
                tick.tick().await;
                let Some(state) = state.upgrade() else {
                    return;
                };
                let membership = TeamMembership(state);
                membership.deliver_idle_inbox();
                if last_heartbeat.elapsed() >= heartbeat_every {
                    last_heartbeat = tokio::time::Instant::now();
                    membership.update(|_| {});
                }
            }
        }))
    }

    /// Deliver queued team mail into the session's background notification channel while idle.
    fn deliver_idle_inbox(&self) {
        let Some(queue) = self.0.queue.as_ref() else {
            return;
        };
        if queue.status().running {
            return;
        }
        let Some(sender) = queue.background_sender() else {
            return;
        };
        let Some((root, id)) = ({
            let member = self.member();
            member
                .as_ref()
                .filter(|member| member.status == TeamSessionStatus::Idle)
                .map(|member| (member.root.clone(), member.id.clone()))
        }) else {
            return;
        };
        let path = inboxes_dir(&root).join(format!("{id}.jsonl"));
        if !path.exists() {
            return;
        }
        let Ok(_lock) = lock_inbox(&root, &id) else {
            return;
        };
        // Re-check membership and queue idle state after acquiring the inbox lock so a run that
        // started concurrently consumes the mailbox at its turn boundary instead.
        let still_idle = {
            let member = self.member();
            member.as_ref().is_some_and(|member| {
                member.id == id && member.root == root && member.status == TeamSessionStatus::Idle
            })
        };
        if !still_idle || queue.status().running {
            return;
        }
        let Ok(contents) = fs::read_to_string(&path) else {
            return;
        };
        let messages = contents
            .lines()
            .filter(|line| !line.trim().is_empty())
            .filter_map(|line| serde_json::from_str::<TeamMessage>(line).ok())
            .collect::<Vec<_>>();
        if messages.iter().any(|message| message.restricted_desktop) {
            self.disable_desktop_if_restricted();
        }
        let notifications = messages
            .into_iter()
            .filter(|message| message.mode != "stop")
            .map(|message| format_message(&message))
            .collect::<Vec<_>>();
        if notifications.is_empty() {
            return;
        }
        if sender.send_when_idle(notifications).unwrap_or(false) {
            let _ = fs::remove_file(&path);
        }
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_name: Option<String>,
    pub text: String,
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub restricted_desktop: bool,
}

/// Format a team message with its sender label and session ID for delivery to an agent turn.
pub(crate) fn format_message(message: &TeamMessage) -> String {
    match message
        .from_name
        .as_deref()
        .map(str::trim)
        .filter(|label| !label.is_empty() && *label != message.from)
    {
        Some(label) => format!(
            "[Team message from {label} ({})]:\n{}",
            message.from, message.text
        ),
        None => format!("[Team message from {}]:\n{}", message.from, message.text),
    }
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
fn write_registration(
    root: &Path,
    session: &TeamSession,
    pid: Option<u32>,
    restricted_desktop: bool,
) -> Result<()> {
    validate_id(&session.id)?;
    let directory = sessions_dir(root);
    fs::create_dir_all(&directory)
        .with_context(|| format!("create team sessions {}", directory.display()))?;
    let path = directory.join(format!("{}.json", session.id));
    let mut temporary = tempfile::NamedTempFile::new_in(&directory)
        .with_context(|| format!("create a registration in {}", directory.display()))?;
    let stored = StoredTeamSession {
        session: session.clone(),
        pid,
        restricted_desktop,
    };
    serde_json::to_writer(temporary.as_file_mut(), &stored)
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
        Some(std::process::id()),
        false,
    )
}

/// Register the session `id` in the team at `root`, keeping the name it registered before.
#[cfg(test)]
pub(crate) fn register(root: &Path, id: &str) -> Result<()> {
    let name = fs::read(sessions_dir(root).join(format!("{id}.json")))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<StoredTeamSession>(&bytes).ok())
        .and_then(|stored| stored.session.name);
    register_named(root, id, name.as_deref())
}

fn list_stored(root: &Path) -> Result<Vec<StoredTeamSession>> {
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
        let Ok(stored) = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<StoredTeamSession>(&bytes).ok())
            .ok_or(())
        else {
            continue;
        };
        let is_stale = stored.session.updated_at < cutoff
            || stored
                .pid
                .is_some_and(|pid| !crate::runtime::daemon::endpoint_is_live(pid));
        if is_stale {
            let _ = fs::remove_file(&path);
            continue;
        }
        sessions.push(stored);
    }
    sessions.sort_by(|left, right| left.session.id.cmp(&right.session.id));
    Ok(sessions)
}

pub(crate) fn list(root: &Path) -> Result<Vec<TeamSession>> {
    Ok(list_stored(root)?
        .into_iter()
        .map(|stored| stored.session)
        .collect())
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
    let known_stored = list_stored(root)?;
    let session = if let Some(stored) = known_stored.iter().find(|entry| entry.session.id == target)
    {
        &stored.session
    } else {
        let mut matching_names = known_stored
            .iter()
            .filter(|entry| entry.session.name.as_deref() == Some(target));
        let stored = matching_names
            .next()
            .with_context(|| format!("team session {target:?} is not registered"))?;
        if matching_names.next().is_some() {
            bail!("team session name {target:?} is ambiguous");
        }
        &stored.session
    };
    let sender_entry = known_stored.iter().find(|entry| entry.session.id == from);
    let from_name = sender_entry
        .and_then(|entry| {
            entry
                .session
                .name
                .clone()
                .or_else(|| entry.session.title.clone())
        })
        .map(|label| label.trim().to_owned())
        .filter(|label| !label.is_empty());
    let restricted_desktop = sender_entry.is_some_and(|entry| entry.restricted_desktop);
    let target = &session.id;
    validate_id(target)?;
    let _lock = lock_inbox(root, target)?;
    let path = inboxes_dir(root).join(format!("{target}.jsonl"));
    let message = TeamMessage {
        from: from.to_owned(),
        from_name,
        text: text.to_owned(),
        mode: mode.to_owned(),
        restricted_desktop,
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
        let store = crate::runtime::storage::transcript::SessionStore::from_sessions_dir(
            directory.path().join("s"),
        );
        let id = crate::runtime::storage::transcript::SessionId::new().to_string();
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
    fn linked_git_worktrees_share_the_default_repository_team() -> Result<()> {
        use std::process::Command;

        let data = tempfile::tempdir()?;
        let base = data.path().join("team");
        let main_repo = data.path().join("repos").join("app");
        let linked_wt = data.path().join("worktrees").join("feature-a");
        let linked_subdir = linked_wt.join("nested");
        let separate_clone = data.path().join("other").join("app");
        fs::create_dir_all(&main_repo)?;
        fs::create_dir_all(&separate_clone)?;
        fs::write(main_repo.join("README.md"), "hello\n")?;
        fs::write(separate_clone.join("README.md"), "other\n")?;

        let run_git = |cwd: &Path, args: &[&str]| {
            let output = Command::new("git")
                .current_dir(cwd)
                .args(args)
                .output()
                .expect("run git");
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        run_git(&main_repo, &["init", "--quiet"]);
        run_git(&main_repo, &["add", "README.md"]);
        run_git(
            &main_repo,
            &[
                "-c",
                "user.name=Team Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--quiet",
                "-m",
                "initial",
            ],
        );
        run_git(
            &main_repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "feat/a",
                linked_wt.to_str().unwrap(),
            ],
        );
        fs::create_dir_all(&linked_subdir)?;
        run_git(&separate_clone, &["init", "--quiet"]);

        let lead = TeamMembership::for_test(&base, &main_repo);
        let mate = TeamMembership::for_test(&base, &linked_wt);
        let nested_mate = TeamMembership::for_test(&base, &linked_subdir);
        let outsider = TeamMembership::for_test(&base, &separate_clone);

        let (lead_team, lead_root) = lead.join("lead", None)?;
        let (mate_team, mate_root) = mate.join("mate", None)?;
        let (nested_team, nested_root) = nested_mate.join("nested", None)?;
        let (outsider_team, outsider_root) = outsider.join("outsider", None)?;

        assert_eq!(lead_team, "app");
        assert_eq!(mate_team, "app");
        assert_eq!(nested_team, "app");
        assert_eq!(outsider_team, "app");
        assert_eq!(lead_root, mate_root);
        assert_eq!(lead_root, nested_root);
        assert_ne!(
            lead_root, outsider_root,
            "distinct clones with the same folder name must stay in separate teams"
        );

        let seen = snapshot(&lead, "lead")?;
        let ids = seen
            .sessions
            .iter()
            .map(|session| session.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["mate", "nested"]);
        assert_eq!(
            seen.sessions[0].workspace.as_deref(),
            Some(linked_wt.display().to_string().as_str())
        );
        assert!(snapshot(&outsider, "outsider")?.sessions.is_empty());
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
    fn stale_task_lock_from_a_crashed_holder_is_recovered() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let lock_path = directory.path().join("tasks.lock");
        // A leftover lock file from a crashed holder holds no kernel lock, so
        // the board stays usable and the advisory lock is taken through it.
        fs::write(&lock_path, "999999:1\n")?;
        let task = create_task(directory.path(), "lead", "recovered", "", &[])?;
        assert_eq!(task.title, "recovered");
        assert!(lock_path.exists());
        Ok(())
    }

    #[test]
    fn dropping_a_membership_keeps_a_registration_taken_over_by_another_process() -> Result<()> {
        let data = tempfile::tempdir()?;
        let base = data.path().join("team");
        let workspace = data.path().join("workspace");
        fs::create_dir_all(&workspace)?;
        let member = TeamMembership::for_test(&base, &workspace);
        let (_, root) = member.join("session-a", None)?;

        // Another process registered the same session id on this board.
        write_registration(
            &root,
            &TeamSession {
                id: "session-a".to_owned(),
                name: None,
                title: None,
                workspace: Some(workspace.to_string_lossy().into_owned()),
                status: TeamSessionStatus::Idle,
                updated_at: now(),
            },
            Some(std::process::id().wrapping_add(1)),
            false,
        )?;
        let registration = sessions_dir(&root).join("session-a.json");

        drop(member);
        assert!(
            registration.exists(),
            "a registration owned by another process must survive this exit"
        );

        // With the board back in this process's name, the exit cleans it up.
        let member = TeamMembership::for_test(&base, &workspace);
        let (_, root) = member.join("session-a", None)?;
        drop(member);
        assert!(!sessions_dir(&root).join("session-a.json").exists());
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

    #[test]
    fn send_snapshots_sender_name_and_formats_delivery_header() -> Result<()> {
        let directory = tempfile::tempdir()?;
        register_named(directory.path(), "session-a", Some("Code reviewer"))?;
        register(directory.path(), "session-b")?;
        register(directory.path(), "session-c")?;

        send(
            directory.path(),
            "session-a",
            "session-b",
            "Please check parser.rs",
            "steer",
        )?;
        send(
            directory.path(),
            "session-c",
            "session-b",
            "No name attached",
            "follow_up",
        )?;

        let messages = drain(directory.path(), "session-b")?;
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].from_name.as_deref(), Some("Code reviewer"));
        assert_eq!(
            format_message(&messages[0]),
            "[Team message from Code reviewer (session-a)]:\nPlease check parser.rs"
        );
        assert_eq!(messages[1].from_name, None);
        assert_eq!(
            format_message(&messages[1]),
            "[Team message from session-c]:\nNo name attached"
        );
        Ok(())
    }

    #[tokio::test]
    async fn idle_member_wakes_on_non_stop_messages_without_stealing_working_or_disabled_mail()
    -> Result<()> {
        let data = tempfile::tempdir()?;
        let base = data.path().join("team");
        let workspace = data.path().join("project");

        // A member whose queue does not enable background input must leave the inbox intact.
        let disabled_queue = crate::runtime::AgentQueueHandle::new_detached();
        let disabled = TeamMembership::for_test_with_queue(&base, &workspace, disabled_queue);
        let (_, root) = disabled.join("disabled", None)?;
        register_named(&root, "lead", Some("Tech lead"))?;
        send(&root, "lead", "disabled", "wait for next run", "follow_up")?;
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(drain(&root, "disabled")?.len(), 1);
        drop(disabled);

        // An idle member with background input enabled wakes on non-stop mail and clears the file.
        let queue = crate::runtime::AgentQueueHandle::new_detached();
        queue.enable_background_input();
        let worker = TeamMembership::for_test_with_queue(&base, &workspace, queue.clone());
        let (_, root) = worker.join("worker", None)?;

        // A stop-only message must not wake an already-idle session.
        send(&root, "lead", "worker", "stop now", "stop")?;
        assert!(
            tokio::time::timeout(Duration::from_millis(250), queue.next_background_input())
                .await
                .is_err(),
            "stop message must not wake an idle member"
        );
        assert_eq!(drain(&root, "worker")?.len(), 1);

        // While working, the background poller must not steal mail from turn-boundary drain.
        let run = worker
            .begin_run("worker", title_from_message("Active task"))
            .expect("working run guard");
        send(&root, "lead", "worker", "steer while working", "steer")?;
        assert!(
            tokio::time::timeout(Duration::from_millis(250), queue.next_background_input())
                .await
                .is_err(),
            "working member must keep mail for turn-boundary consumption"
        );
        assert_eq!(drain(&root, "worker")?.len(), 1);
        drop(run);

        // Once idle again, a non-stop message wakes the session with sender identity preserved.
        send(&root, "lead", "worker", "Review PR #42", "follow_up")?;
        let notification =
            tokio::time::timeout(Duration::from_secs(2), queue.next_background_input()).await?;
        assert_eq!(
            notification,
            crate::runtime::BackgroundInput::Notification(
                "[Team message from Tech lead (lead)]:\nReview PR #42".to_owned()
            )
        );
        assert!(
            drain(&root, "worker")?.is_empty(),
            "inbox should be removed after notification delivery"
        );
        Ok(())
    }

    #[tokio::test]
    async fn restricted_sender_propagates_desktop_restriction_to_idle_recipient() -> Result<()> {
        let data = tempfile::tempdir()?;
        let base = data.path().join("team");
        let workspace = data.path().join("project");

        let sender_cu = crate::runtime::ComputerUseControl::default();
        sender_cu.disable_for_shared_session();
        let sender = TeamMembership(Arc::new(MembershipState {
            base: Some(base.clone()),
            workspace: workspace.clone(),
            name: None,
            queue: None,
            computer_use: Some(sender_cu),
            member: Mutex::new(None),
        }));
        let recipient_cu = crate::runtime::ComputerUseControl::default();
        assert!(recipient_cu.is_available());
        let recipient_queue = crate::runtime::AgentQueueHandle::new_detached();
        recipient_queue.enable_background_input();
        let recipient = TeamMembership(Arc::new(MembershipState {
            base: Some(base.clone()),
            workspace: workspace.clone(),
            name: None,
            queue: Some(recipient_queue.clone()),
            computer_use: Some(recipient_cu.clone()),
            member: Mutex::new(None),
        }));

        let (_, root) = sender.join("sender", None)?;
        recipient.join("recipient", None)?;
        send(
            &root,
            "sender",
            "recipient",
            "take over desktop",
            "follow_up",
        )?;

        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            recipient_queue.next_background_input(),
        )
        .await?;
        assert!(
            !recipient_cu.is_available(),
            "receiving a team message from a desktop-restricted sender must disable recipient desktop access"
        );
        Ok(())
    }

    #[test]
    fn dead_pid_leave_drop_and_pending_update_release_tasks() -> Result<()> {
        let data = tempfile::tempdir()?;
        let base = data.path().join("team");
        let workspace = data.path().join("project");
        let lead = TeamMembership::for_test(&base, &workspace);
        let mate = TeamMembership::for_test(&base, &workspace);
        let (_, root) = lead.join("lead", None)?;
        mate.join("mate", None)?;

        let active = create_task(&root, "lead", "active work", "", &[])?;
        let done = create_task(&root, "lead", "finished work", "", &[])?;
        claim_task(&root, &active.id, "mate")?;
        claim_task(&root, &done.id, "mate")?;
        update_task(&root, &done.id, Some("completed"), None, None, None)?;

        // Leaving releases in_progress tasks owned by the departing member while keeping completed ones.
        mate.leave();
        let tasks = list_tasks(&root)?;
        let active_after = tasks.iter().find(|task| task.id == active.id).unwrap();
        assert_eq!(active_after.status, "pending");
        assert_eq!(active_after.owner, None);
        let done_after = tasks.iter().find(|task| task.id == done.id).unwrap();
        assert_eq!(done_after.status, "completed");
        assert_eq!(done_after.owner.as_deref(), Some("mate"));

        // Dropping the last membership handle releases in_progress tasks too.
        let mate2 = TeamMembership::for_test(&base, &workspace);
        mate2.join("mate2", None)?;
        claim_task(&root, &active.id, "mate2")?;
        drop(mate2);
        let tasks = list_tasks(&root)?;
        let active_after_drop = tasks.iter().find(|task| task.id == active.id).unwrap();
        assert_eq!(active_after_drop.status, "pending");
        assert_eq!(active_after_drop.owner, None);

        // Resetting status back to pending without an explicit owner clears owner.
        claim_task(&root, &active.id, "lead")?;
        let reset = update_task(&root, &active.id, Some("pending"), None, None, None)?;
        assert_eq!(reset.status, "pending");
        assert_eq!(reset.owner, None);

        // A dead local PID registration is pruned immediately and its in_progress task can be claimed.
        #[cfg(unix)]
        {
            let mut child = std::process::Command::new("true").spawn()?;
            let dead_pid = child.id();
            child.wait()?;
            assert!(!crate::runtime::daemon::endpoint_is_live(dead_pid));

            write_registration(
                &root,
                &TeamSession {
                    id: "crashed".to_owned(),
                    name: Some("Crashed worker".to_owned()),
                    title: None,
                    workspace: None,
                    status: TeamSessionStatus::Working,
                    updated_at: now(),
                },
                Some(dead_pid),
                false,
            )?;
            // Mark the task in_progress owned by the dead PID member directly.
            update_task(
                &root,
                &active.id,
                Some("in_progress"),
                Some("crashed"),
                None,
                None,
            )?;
            let claimed = claim_task(&root, &active.id, "lead")?;
            assert_eq!(claimed.status, "in_progress");
            assert_eq!(claimed.owner.as_deref(), Some("lead"));
            assert!(
                list(&root)?.iter().all(|session| session.id != "crashed"),
                "dead PID registration should be removed"
            );
        }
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
    pub entries: Vec<crate::runtime::SubagentHistoryEntry>,
}

/// What the registered team session `id` did, read from its saved conversation in `store`.
pub(crate) fn session_history(
    root: &Path,
    store: &crate::runtime::storage::transcript::SessionStore,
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
        .parse::<crate::runtime::storage::transcript::SessionId>()
        .with_context(|| format!("team session {id:?} has no saved conversation"))?;
    let reader = crate::runtime::session_read::SessionReadHandle {
        source: crate::runtime::session_read::SessionReadSource::Persistent {
            store: store.clone(),
            id: session_id,
        },
        working_directory: PathBuf::new(),
        compaction_active: Default::default(),
        image_auto_resize: crate::runtime::ImageAutoResizeHandle::new(false, None),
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
        let messages = crate::runtime::session_rpc::pi_agent_messages(snapshot.messages)?;
        let recorded = crate::runtime::subagent_history::history_from_messages(&messages);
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

/// Retry cadence for the advisory task-board lock.
const TASK_LOCK_RETRY_MS: u64 = 20;
const TASK_LOCK_MAX_ATTEMPTS: usize = 100;

/// Mutual exclusion for the shared task board, held through an OS advisory
/// lock on the open `tasks.lock` file. The kernel releases the lock when the
/// holder's file descriptor closes, including after a crash, so a stale lock
/// can never be stolen from a live owner and a released lock can never be
/// deleted by a returning one. The lock file itself stays in place; removing
/// it on release would race a concurrent opener the same way the previous
/// create-and-delete scheme did.
struct TaskLock {
    file: File,
}

impl TaskLock {
    fn try_acquire(root: &Path) -> Result<Option<Self>> {
        fs::create_dir_all(root)
            .with_context(|| format!("create team directory {}", root.display()))?;
        let path = root.join("tasks.lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("open team tasks lock {}", path.display()))?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Some(Self { file })),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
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

impl Drop for TaskLock {
    fn drop(&mut self) {
        // Release the advisory lock explicitly; closing the file would do it,
        // but unlocking here keeps the release point obvious and reads the
        // held descriptor.
        let _ = self.file.unlock();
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

/// Release any `in_progress` tasks owned by `owner` when the member leaves or closes.
fn release_member_tasks(root: &Path, owner: &str) -> Result<()> {
    if !tasks_path(root).exists() {
        return Ok(());
    }
    let _lock = TaskLock::acquire(root)?;
    let mut store = read_tasks(root)?;
    let timestamp = now();
    let mut changed = false;
    for task in &mut store.tasks {
        if task.status == "in_progress" && task.owner.as_deref() == Some(owner) {
            task.status = "pending".to_owned();
            task.owner = None;
            task.updated_at = timestamp;
            changed = true;
        }
    }
    if changed {
        write_tasks(root, &store)?;
    }
    Ok(())
}

/// Reset `in_progress` tasks whose owner is no longer in the team's live sessions directory.
///
/// Skips reclamation when no `sessions/` directory exists so standalone task-board unit tests
/// continue to work without session registrations.
fn reclaim_orphaned_tasks(root: &Path, store: &mut TaskStore) -> Result<bool> {
    if !sessions_dir(root).is_dir() {
        return Ok(false);
    }
    if !store
        .tasks
        .iter()
        .any(|task| task.status == "in_progress" && task.owner.is_some())
    {
        return Ok(false);
    }
    let live_ids = list(root)?
        .into_iter()
        .map(|session| session.id)
        .collect::<std::collections::HashSet<_>>();
    let timestamp = now();
    let mut changed = false;
    for task in &mut store.tasks {
        if task.status == "in_progress"
            && task
                .owner
                .as_deref()
                .is_some_and(|owner| !live_ids.contains(owner))
        {
            task.status = "pending".to_owned();
            task.owner = None;
            task.updated_at = timestamp;
            changed = true;
        }
    }
    Ok(changed)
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
        if status == "pending" && owner.is_none() {
            task.owner = None;
        }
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
    if reclaim_orphaned_tasks(root, &mut store)? {
        write_tasks(root, &store)?;
    }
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
    let mut store = read_tasks(root)?;
    if reclaim_orphaned_tasks(root, &mut store)? {
        write_tasks(root, &store)?;
    }
    Ok(store.tasks)
}
