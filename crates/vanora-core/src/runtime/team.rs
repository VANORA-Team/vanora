//! Team mode: independent sessions that joined one team, with a file-backed mailbox and a shared
//! task board.
//!
//! Subagents share an in-memory manager; separate sessions need a transport that survives
//! process boundaries. A session is no team member until it joins: the reader joins with
//! `/team join`, and the agent joins the first time it messages another session or works the
//! shared task board. Each team keeps its own directory, `<data>/team/teams/<key>/`, where
//! `inboxes/<id>.jsonl` holds its mail. The user state database stores the shared board and
//! member registrations by team. A team is the workspace's unless the reader names one, so sessions in
//! unrelated projects never see each other, and a session that joined no team sees no team.
//!
//! A member's registration is the live part: a heartbeat keeps it fresh, says whether the
//! session is working, and removes it when the session closes. The membership is the lasting
//! part: a session keeps its place in the team until it leaves on purpose, so it is listed as
//! a member while its session is closed, keeps the mail it was sent, and is a member again
//! when it is opened. A process that dies without leaving goes offline and comes back the
//! same way.

use std::{
    fs::{self, File, OpenOptions},
    future::Future,
    io::Write,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex, RwLock, Weak},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use fs2::FileExt;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use super::storage::state;
use serde::{Deserialize, Serialize};

/// How long a registration stays listed without a refresh: a few missed heartbeats.
pub(super) const SESSION_TTL_SECS: u64 = 120;

/// The most members of one team may have their sessions open when a session opens another one.
/// A person can open as many sessions as they want; this bounds what an agent can start by
/// itself, each of which is a worker with its own agents and model spend.
pub(crate) const MAX_OPEN_MEMBERS: usize = 8;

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
    /// Whether the member's session is open on this host. A member whose session is closed
    /// keeps its place on the team and reads as offline.
    #[serde(default = "online_by_default")]
    pub online: bool,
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

    /// What the member is doing: `offline` while its session is closed, else `working` or
    /// `idle`.
    pub fn state(&self) -> &'static str {
        if !self.online {
            return "offline";
        }
        match self.status {
            TeamSessionStatus::Working => "working",
            TeamSessionStatus::Idle => "idle",
        }
    }
}

/// Registrations written before a session could be offline carry no such field.
fn online_by_default() -> bool {
    true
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
    /// The Core the session runs in, which opens the teammates it asks for. A session holds it
    /// weakly: a worker must never keep the Core, or the database lease it holds, alive.
    creator: RwLock<Option<Weak<dyn TeamMemberCreator>>>,
}

/// What a session in a team asks for when it creates a teammate.
#[derive(Clone, Debug)]
pub(crate) struct TeamMemberRequest {
    /// The session that asks for the teammate.
    pub creator: String,
    /// The directory the teammate works in; the creator's when left out.
    pub workspace: Option<PathBuf>,
    /// The name the teammate is known by.
    pub name: Option<String>,
}

/// What opens teammates for a session: the Core it runs in, which owns the workers. A session
/// that runs without a Core to ask cannot create teammates.
pub(crate) trait TeamMemberCreator: Send + Sync {
    /// Open a new conversation in the request's workspace that joins the team the creator is in,
    /// saved and ready to work, and return its session ID once it has joined, so that mail
    /// addressed to it finds a member.
    fn create_member(
        self: Arc<Self>,
        request: TeamMemberRequest,
    ) -> Pin<Box<dyn Future<Output = Result<String>> + Send>>;
}

/// A session's team as a session list shows it.
pub(crate) struct JoinedTeam {
    pub(crate) team: String,
    /// Tells teams with the same name in different workspaces apart.
    pub(crate) root: PathBuf,
    pub(crate) session: TeamSession,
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
        let _ = unregister(&self.root, &self.id);
    }
}

fn unregister(root: &Path, id: &str) -> Result<()> {
    let (path, team) = team_storage(root);
    let Some(mut connection) = state::open_existing(&path)? else {
        return Ok(());
    };
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if member_registration(&transaction, team, id)?
        .is_some_and(|record| record.pid != Some(std::process::id()))
    {
        return Ok(());
    }
    transaction.execute(
        "DELETE FROM team_members WHERE team = ?1 AND id = ?2",
        params![team, id],
    )?;
    release_member_tasks(&transaction, team, id)?;
    transaction.commit()?;
    Ok(())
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
            creator: RwLock::new(None),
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
            creator: RwLock::new(None),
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
            creator: RwLock::new(None),
        }))
    }

    /// Let the session create teammates through `creator`, the Core it runs in.
    pub(crate) fn set_creator(&self, creator: Weak<dyn TeamMemberCreator>) {
        *self
            .0
            .creator
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(creator);
    }

    /// The Core that opens teammates for this session, when it has one.
    pub(crate) fn creator(&self) -> Option<Weak<dyn TeamMemberCreator>> {
        self.0
            .creator
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Join the team named `team` at `root`, the team another member is in, as the session `id`.
    /// A session joins the team it is asked to by its directory, as its own workspace would name
    /// a team of its own.
    pub(crate) fn join_team_at(&self, id: &str, team: &str, root: &Path) -> Result<()> {
        self.join_at(id, team.to_owned(), root.to_path_buf(), None)
            .map(drop)
    }

    /// Whether a member of the team the session `id` is in already goes by `name`. A team
    /// addresses its members by name, so two with one name could not be told apart.
    pub(crate) fn member_named(&self, id: &str, name: &str) -> Result<bool> {
        let Some((_, root)) = self.current(id) else {
            return Ok(false);
        };
        Ok(list(&root)?
            .iter()
            .any(|session| session.name.as_deref() == Some(name)))
    }

    /// How many members of the team the session `id` is in have their sessions open.
    pub(crate) fn open_members(&self, id: &str) -> Result<usize> {
        let Some((_, root)) = self.current(id) else {
            return Ok(0);
        };
        Ok(list(&root)?.iter().filter(|session| session.online).count())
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

    /// Team tools require a data directory, even before the first registration.
    pub(crate) fn available(&self) -> bool {
        self.0.base.is_some()
    }

    /// Whether this session is currently joined to any team.
    pub(crate) fn is_joined(&self) -> bool {
        self.member().is_some()
    }

    /// The team the session joined, if any, and what it registered there.
    pub(crate) fn joined(&self) -> Option<JoinedTeam> {
        let member = self.member();
        member.as_ref().map(|member| JoinedTeam {
            team: member.team.clone(),
            root: member.root.clone(),
            session: self.record(member),
        })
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
        self.join_at(id, team, root, None)
    }

    /// Join the team named `team` at `root` as the session `id`, leaving any team it was in.
    /// The team becomes the session's lasting one: only leaving takes it away. `restored` is the
    /// registration the session had when it closed, whose title it keeps.
    fn join_at(
        &self,
        id: &str,
        team: String,
        root: PathBuf,
        restored: Option<&StoredTeamSession>,
    ) -> Result<(String, PathBuf)> {
        validate_id(id)?;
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
            let title = member
                .as_ref()
                .and_then(|member| member.title.clone())
                .or_else(|| restored.and_then(|stored| stored.session.title.clone()));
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
            if let Err(error) = self.remember(member.as_ref().expect("joined just now")) {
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

    /// The team the session `id` is in, joining the team it belongs to or the workspace's team
    /// first when it is in none.
    pub(crate) fn ensure_joined(&self, id: &str) -> Result<PathBuf> {
        match self.current(id) {
            Some((_, root)) => {
                if self.is_desktop_restricted() {
                    self.update(|_| {});
                }
                Ok(root)
            }
            None => match self.restore(id)? {
                Some((_, root)) => Ok(root),
                // A session that is open somewhere else is on its team there. Joining the
                // workspace team in its name here would give it two members and two mailboxes.
                None if self.held_elsewhere(id)? => {
                    bail!("this session is on its team in another process that has it open")
                }
                None => self.join(id, None).map(|(_, root)| root),
            },
        }
    }

    /// Return the session `id` to the team it belongs to, if it is in none. A session's
    /// membership outlasts the worker that had it open, so opening it makes it a member again.
    /// Returns the team it joined, or `None` while it belongs to none, and while another process
    /// has it on the team.
    pub(crate) fn restore(&self, id: &str) -> Result<Option<(String, PathBuf)>> {
        validate_id(id)?;
        if self.current(id).is_some() {
            return Ok(None);
        }
        let Some(base) = self.0.base.as_deref() else {
            return Ok(None);
        };
        let Some(connection) = state::open_existing(&base_state_path(base))? else {
            return Ok(None);
        };
        let Some(membership) = membership_of(&connection, id)? else {
            return Ok(None);
        };
        drop(connection);
        if held_elsewhere(&membership) {
            return Ok(None);
        }
        let root = team_root(base, &membership.key);
        self.join_at(id, membership.name, root, Some(&membership.session))
            .map(Some)
    }

    /// Whether another process has the session `id` on its team right now.
    fn held_elsewhere(&self, id: &str) -> Result<bool> {
        let Some(base) = self.0.base.as_deref() else {
            return Ok(false);
        };
        let Some(connection) = state::open_existing(&base_state_path(base))? else {
            return Ok(false);
        };
        Ok(membership_of(&connection, id)?
            .as_ref()
            .is_some_and(held_elsewhere))
    }

    /// Leave the team, removing the registration and releasing any in-progress tasks, and end
    /// the membership. Returns the team left.
    pub(crate) fn leave(&self) -> Option<String> {
        let (team, id) = self.detach()?;
        if let Some(base) = self.0.base.as_deref()
            && let Err(error) = remove_membership(base, &id)
        {
            log::warn!("vanora: could not end the team membership of {id}: {error:#}");
        }
        Some(team)
    }

    /// Take the session out of the team's live roster, as closing it does, without ending its
    /// membership: it is a member again when it is opened. Returns the team and the session's id,
    /// or `None` while it is in no team.
    pub(crate) fn detach(&self) -> Option<(String, String)> {
        let removed = self.member().take();
        let left = removed
            .as_ref()
            .map(|member| (member.team.clone(), member.id.clone()));
        drop(removed);
        left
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
        let _ = self.remember(member);
    }

    /// Keep the session's lasting place in the team in step with its live registration.
    fn remember(&self, member: &Member) -> Result<()> {
        write_membership(
            &member.root,
            &member.team,
            &StoredTeamSession {
                session: self.record(member),
                pid: Some(std::process::id()),
                restricted_desktop: self.is_desktop_restricted(),
            },
        )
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
            online: true,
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
        // started concurrently consumes the mailbox at its turn boundary instead. The membership
        // is held from here until the mailbox is taken: closing the session takes the same lock,
        // so mail is delivered to this conversation or left for the one it is addressed to, and
        // never handed to the conversation that replaced it.
        let member = self.member();
        let still_idle = member.as_ref().is_some_and(|member| {
            member.id == id && member.root == root && member.status == TeamSessionStatus::Idle
        });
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

fn team_storage(root: &Path) -> (PathBuf, &str) {
    if let Some(base) = root
        .parent()
        .filter(|p| p.ends_with("teams"))
        .and_then(Path::parent)
        && let Some(team) = root.file_name().and_then(std::ffi::OsStr::to_str)
    {
        let directory = if base.ends_with("team") {
            base.parent().unwrap_or(base)
        } else {
            base
        };
        return (state::path(directory), team);
    }
    (state::path(root), "")
}

/// The state database every team under `base` is stored in.
fn base_state_path(base: &Path) -> PathBuf {
    let directory = if base.ends_with("team") {
        base.parent().unwrap_or(base)
    } else {
        base
    };
    state::path(directory)
}

/// The directory of the team with `key`, under the teams of `base`.
fn team_root(base: &Path, key: &str) -> PathBuf {
    base.join("teams").join(key)
}

/// A session's lasting place in a team: which team it belongs to, and its registration as it
/// last was. It outlives the worker that had the session open.
#[derive(Clone, Debug)]
struct StoredMembership {
    /// The team's directory name, which tells teams with the same name apart.
    key: String,
    /// The team's name as it reads to a person.
    name: String,
    session: StoredTeamSession,
}

/// The memberships of one team, or of every team without `team`, with their session ids.
fn read_memberships(
    connection: &Connection,
    team: Option<&str>,
) -> Result<Vec<(String, StoredMembership)>> {
    let mut query = connection.prepare(
        "SELECT id, team, name, record FROM team_memberships
         WHERE (?1 IS NULL OR team = ?1) ORDER BY id",
    )?;
    let rows = query
        .query_map(params![team], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut memberships = Vec::new();
    for (id, key, name, record) in rows {
        // A row that does not name a team directory, or a session, cannot be located.
        if !is_team_key(&key) || validate_id(&id).is_err() {
            eprintln!("vanora: ignoring unreadable team membership {id:?} in team {key:?}");
            continue;
        }
        memberships.push((
            id,
            StoredMembership {
                key,
                name,
                session: serde_json::from_str(&record)?,
            },
        ));
    }
    Ok(memberships)
}

/// Whether `key` is a team directory name, as [`team_dir`] makes it.
fn is_team_key(key: &str) -> bool {
    !key.is_empty()
        && key.chars().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
        })
}

/// Whether another process has the session on its team right now: it registered the member
/// recently, and that process is still running.
fn held_elsewhere(membership: &StoredMembership) -> bool {
    let stored = &membership.session;
    stored.pid.is_some_and(|pid| {
        pid != std::process::id() && crate::runtime::daemon::endpoint_is_live(pid)
    }) && now().saturating_sub(stored.session.updated_at) < SESSION_TTL_SECS
}

fn membership_of(connection: &Connection, id: &str) -> Result<Option<StoredMembership>> {
    let row: Option<(String, String, String)> = connection
        .query_row(
            "SELECT team, name, record FROM team_memberships WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    row.map(|(key, name, record)| {
        Ok(StoredMembership {
            key,
            name,
            session: serde_json::from_str(&record)?,
        })
    })
    .transpose()
}

/// Record the session's lasting place in the team at `root`, named `name`.
fn write_membership(root: &Path, name: &str, record: &StoredTeamSession) -> Result<()> {
    let (path, team) = team_storage(root);
    let mut connection = state::open(&path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute(
        "INSERT OR IGNORE INTO team_rosters (team) VALUES (?1)",
        [team],
    )?;
    transaction.execute(
        "INSERT INTO team_memberships (id, team, name, record) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(id) DO UPDATE SET team = excluded.team, name = excluded.name, record = excluded.record",
        params![record.session.id, team, name, serde_json::to_string(record)?],
    )?;
    transaction.commit()?;
    Ok(())
}

fn remove_membership(base: &Path, id: &str) -> Result<()> {
    let mut connection = state::open(&base_state_path(base))?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute("DELETE FROM team_memberships WHERE id = ?1", [id])?;
    transaction.commit()?;
    Ok(())
}

/// Whether `id` is on the team's live roster: its session is open on this host. A member whose
/// session is closed keeps its place on the team, but not work that its tasks would hold until
/// it is back.
fn is_live_member(connection: &Connection, team: &str, id: &str) -> Result<bool> {
    Ok(list_members(connection, team)?
        .iter()
        .any(|stored| stored.session.id == id))
}

/// The team's directory name for the workspace, which every member of its default team shares.
pub(crate) fn workspace_team_key(agent_user_dir: &Path, workspace: &Path) -> Option<String> {
    let base = base_dir(agent_user_dir)?;
    let root = team_dir(&base, &workspace_team_name(workspace), Some(workspace));
    root.file_name()
        .and_then(std::ffi::OsStr::to_str)
        .map(str::to_owned)
}

/// A session's lasting place in a team, for a list of sessions that may have no worker here.
#[derive(Clone, Debug)]
pub(crate) struct TeamPlace {
    pub session_id: String,
    /// The team's name as it reads to a person.
    pub team: String,
    /// The team's directory name, which tells teams with the same name apart.
    pub key: String,
    /// The directory the session works in.
    pub workspace: Option<String>,
}

/// Take a deleted session out of the team it belonged to: its membership, its live registration
/// in every team, and the mail kept for it. A session that can never be opened again leaves, as
/// it would on purpose.
pub(crate) fn forget(agent_user_dir: &Path, id: &str) -> Result<()> {
    validate_id(id)?;
    let Some(base) = base_dir(agent_user_dir) else {
        return Ok(());
    };
    let mut connection = state::open(&base_state_path(&base))?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let memberships = read_memberships(&transaction, None)?
        .into_iter()
        .filter(|(member, _)| member == id)
        .map(|(_, membership)| membership)
        .collect::<Vec<_>>();
    transaction.execute("DELETE FROM team_memberships WHERE id = ?1", [id])?;
    transaction.execute("DELETE FROM team_members WHERE id = ?1", [id])?;
    transaction.commit()?;
    for membership in memberships {
        let inbox = inboxes_dir(&team_root(&base, &membership.key));
        let _ = fs::remove_file(inbox.join(format!("{id}.jsonl")));
        let _ = fs::remove_file(inbox.join(format!("{id}.lock")));
    }
    Ok(())
}

/// The team every session of this user belongs to, whether or not it is open.
pub(crate) fn memberships(agent_user_dir: &Path) -> Result<Vec<TeamPlace>> {
    let Some(base) = base_dir(agent_user_dir) else {
        return Ok(Vec::new());
    };
    let Some(connection) = state::open_existing(&base_state_path(&base))? else {
        return Ok(Vec::new());
    };
    Ok(read_memberships(&connection, None)?
        .into_iter()
        .map(|(session_id, membership)| TeamPlace {
            session_id,
            team: membership.name,
            key: membership.key,
            workspace: membership.session.session.workspace,
        })
        .collect())
}

fn inboxes_dir(root: &Path) -> PathBuf {
    root.join("inboxes")
}

fn member_registration(
    connection: &Connection,
    team: &str,
    id: &str,
) -> Result<Option<StoredTeamSession>> {
    let record: Option<String> = connection
        .query_row(
            "SELECT registration FROM team_members WHERE team = ?1 AND id = ?2",
            params![team, id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(record
        .map(|record| serde_json::from_str(&record))
        .transpose()?)
}

/// Write `session`'s registration into the team at `root`, replacing the one before.
fn write_registration(
    root: &Path,
    session: &TeamSession,
    pid: Option<u32>,
    restricted_desktop: bool,
) -> Result<()> {
    validate_id(&session.id)?;
    let (path, team) = team_storage(root);
    let mut connection = state::open(&path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let stored = StoredTeamSession {
        session: session.clone(),
        pid,
        restricted_desktop,
    };
    transaction.execute(
        "INSERT OR IGNORE INTO team_rosters (team) VALUES (?1)",
        [team],
    )?;
    transaction.execute(
        "INSERT INTO team_members (team, id, updated_at, registration) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(team, id) DO UPDATE SET updated_at = excluded.updated_at, registration = excluded.registration",
        params![team, session.id, session.updated_at, serde_json::to_string(&stored)?],
    )?;
    // Sweep all teams so a team with no remaining members is also reclaimed.
    transaction.execute(
        "DELETE FROM team_members WHERE updated_at < ?1",
        [now().saturating_sub(SESSION_TTL_SECS)],
    )?;
    transaction.commit()?;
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
            online: true,
            updated_at: now(),
        },
        Some(std::process::id()),
        false,
    )
}

/// Register the session `id` in the team at `root`, keeping the name it registered before.
#[cfg(test)]
pub(crate) fn register(root: &Path, id: &str) -> Result<()> {
    let (path, team) = team_storage(root);
    let name = if let Some(connection) = state::open_existing(&path)? {
        member_registration(&connection, team, id)?.and_then(|stored| stored.session.name)
    } else {
        None
    };
    register_named(root, id, name.as_deref())
}

fn list_stored(root: &Path) -> Result<Vec<StoredTeamSession>> {
    let (path, team) = team_storage(root);
    let Some(connection) = state::open_existing(&path)? else {
        return Ok(Vec::new());
    };
    let mut members = list_members(&connection, team)?;
    // A member whose session is closed keeps its place on the team until it leaves.
    for (id, membership) in read_memberships(&connection, Some(team))? {
        if members.iter().any(|stored| stored.session.id == id) {
            continue;
        }
        let mut stored = membership.session;
        stored.pid = None;
        stored.session.online = false;
        stored.session.status = TeamSessionStatus::Idle;
        members.push(stored);
    }
    members.sort_by(|left, right| left.session.id.cmp(&right.session.id));
    Ok(members)
}

fn list_members(connection: &Connection, team: &str) -> Result<Vec<StoredTeamSession>> {
    let cutoff = now().saturating_sub(SESSION_TTL_SECS);
    let mut query = connection.prepare(
        "SELECT registration FROM team_members WHERE team = ?1 AND updated_at >= ?2 ORDER BY id",
    )?;
    let records = query
        .query_map(params![team, cutoff], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut members = Vec::new();
    for record in records {
        let stored: StoredTeamSession = serde_json::from_str(&record)?;
        if stored
            .pid
            .is_some_and(|pid| !crate::runtime::daemon::endpoint_is_live(pid))
        {
            // A heartbeat may have replaced this registration since it was read.
            connection.execute(
                "DELETE FROM team_members WHERE team = ?1 AND id = ?2 AND registration = ?3",
                params![team, stored.session.id, record],
            )?;
        } else {
            members.push(stored);
        }
    }
    Ok(members)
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
        // Closing the last session keeps it on the team, away until it is opened again.
        drop(lead);
        let left = list(&root)?;
        assert_eq!(
            left.iter()
                .map(|session| session.id.as_str())
                .collect::<Vec<_>>(),
            ["lead"]
        );
        assert!(!left[0].online);
        assert_eq!(left[0].state(), "offline");
        Ok(())
    }

    #[test]
    fn a_deleted_session_leaves_its_team() -> Result<()> {
        let data = tempfile::tempdir()?;
        let agent_user_dir = data.path().join("agents");
        let base = base_dir(&agent_user_dir).expect("the team directory");
        let workspace = data.path().join("project");
        let lead = TeamMembership::for_test(&base, &workspace);
        let (_, root) = lead.join("lead", None)?;
        let mate = TeamMembership::for_test(&base, &workspace);
        mate.join("mate", None)?;
        drop(mate);
        assert!(list(&root)?.iter().any(|session| session.id == "mate"));

        forget(&agent_user_dir, "mate")?;
        assert!(list(&root)?.iter().all(|session| session.id != "mate"));
        Ok(())
    }

    #[test]
    fn a_member_stays_in_its_team_until_it_leaves_on_purpose() -> Result<()> {
        let data = tempfile::tempdir()?;
        let base = data.path().join("team");
        let workspace = data.path().join("project");
        let lead = TeamMembership::for_test(&base, &workspace);
        let (_, root) = lead.join("lead", None)?;
        let mate = TeamMembership::for_test(&base, &workspace);
        mate.join("mate", None)?;
        let task = create_task(&root, "lead", "Review the parser", "", &[])?;
        claim_task(&root, &task.id, "mate")?;

        // The member's session closed. It is still a member, without the work it held.
        drop(mate);
        let members = list(&root)?;
        assert_eq!(
            members
                .iter()
                .map(|session| session.id.as_str())
                .collect::<Vec<_>>(),
            ["lead", "mate"],
            "closing a session does not end its membership"
        );
        assert!(members[0].online);
        assert!(!members[1].online, "the closed session is away");
        assert_eq!(members[1].state(), "offline");
        let tasks = list_tasks(&root)?;
        assert_eq!(tasks[0].status, "pending");
        assert_eq!(tasks[0].owner, None);

        // Mail its teammates sent while it was away waits for it.
        send(&root, "lead", "mate", "Please check parser.rs", "follow_up")?;
        assert_eq!(drain(&root, "mate")?.len(), 1);

        // Leaving on purpose ends the membership.
        let returning = TeamMembership::for_test(&base, &workspace);
        returning.join("mate", None)?;
        assert_eq!(returning.leave().as_deref(), Some("project"));
        drop(returning);
        assert!(list(&root)?.iter().all(|session| session.id != "mate"));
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
                online: true,
                updated_at: now(),
            },
            Some(std::process::id().wrapping_add(1)),
            false,
        )?;
        let (path, team) = team_storage(&root);
        drop(member);
        assert!(member_registration(&state::open(&path)?, team, "session-a")?.is_some());

        // With the board back in this process's name, the exit cleans it up.
        let member = TeamMembership::for_test(&base, &workspace);
        let (_, root) = member.join("session-a", None)?;
        drop(member);
        let (path, team) = team_storage(&root);
        assert!(member_registration(&state::open(&path)?, team, "session-a")?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_mailbox_loses_no_messages() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().to_path_buf();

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
            creator: RwLock::new(None),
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
            creator: RwLock::new(None),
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
        update_task(&root, &done.id, Some("completed"), None, None, None, None)?;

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
        let reset = update_task(&root, &active.id, Some("pending"), None, None, None, None)?;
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
                    online: true,
                    updated_at: now(),
                },
                Some(dead_pid),
                false,
            )?;
            // Leave the task in_progress under the dead member, as a process that dies while it
            // holds a task does. The board is written directly: assigning work to a member that
            // is not online is refused.
            let (path, team) = team_storage(&root);
            let connection = state::open(&path)?;
            let mut store = read_tasks(&connection, team)?;
            if let Some(task) = store.tasks.iter_mut().find(|task| task.id == active.id) {
                task.status = "in_progress".to_owned();
                task.owner = Some("crashed".to_owned());
            }
            write_tasks(&connection, team, &store)?;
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) dispatches: Vec<TeamDispatch>,
}

/// A member's explicit link from a board task to work it delegated.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct TeamDispatch {
    pub reference: String,
    pub owner: String,
    pub store: PathBuf,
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
    // Only a member is read; the store also holds every other saved session.
    let member = list(root)?
        .into_iter()
        .find(|session| session.id == id)
        .with_context(|| format!("team session {id:?} is not registered"))?;
    let session_id = id
        .parse::<crate::runtime::storage::transcript::SessionId>()
        .with_context(|| format!("team session {id:?} has no saved conversation"))?;
    let reader = crate::runtime::session_read::SessionReadHandle {
        interrupted_goal_entry: Default::default(),
        source: crate::runtime::session_read::SessionReadSource::Persistent {
            store: store.clone(),
            id: session_id,
        },
        working_directory: PathBuf::new(),
        compaction_active: Default::default(),
        image_auto_resize: crate::runtime::ImageAutoResizeHandle::new(false, None),
        selection: None,
        sandbox_capabilities: Default::default(),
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

fn read_tasks(connection: &Connection, team: &str) -> Result<TaskStore> {
    let board: Option<String> = connection
        .query_row(
            "SELECT board FROM team_boards WHERE team = ?1",
            [team],
            |row| row.get(0),
        )
        .optional()?;
    Ok(board
        .map(|board| serde_json::from_str(&board))
        .transpose()?
        .unwrap_or_default())
}

fn write_tasks(connection: &Connection, team: &str, store: &TaskStore) -> Result<()> {
    connection.execute(
        "INSERT INTO team_boards (team, board) VALUES (?1, ?2)
         ON CONFLICT(team) DO UPDATE SET board = excluded.board",
        params![team, serde_json::to_string(store)?],
    )?;
    Ok(())
}

pub(crate) fn import_board(
    connection: &Connection,
    team: &str,
    raw: &[u8],
    had_roster: bool,
) -> Result<()> {
    let board: TaskStore = serde_json::from_slice(raw)?;
    let payload = serde_json::to_string(&board)?;
    connection.execute(
        "INSERT INTO team_boards (team, board) VALUES (?1, ?2) ON CONFLICT(team) DO NOTHING",
        params![team, payload],
    )?;
    let saved: String = connection.query_row(
        "SELECT board FROM team_boards WHERE team = ?1",
        [team],
        |row| row.get(0),
    )?;
    anyhow::ensure!(saved == payload, "conflicting saved team board {team}");
    if had_roster {
        connection.execute(
            "INSERT OR IGNORE INTO team_rosters (team) VALUES (?1)",
            [team],
        )?;
    }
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
    let (path, team) = team_storage(root);
    let mut connection = state::open(&path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut store = read_tasks(&transaction, team)?;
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
        dispatches: Vec::new(),
    };
    store.tasks.push(task.clone());
    write_tasks(&transaction, team, &store)?;
    transaction.commit()?;
    Ok(task)
}

/// Release any `in_progress` tasks owned by `owner` when the member leaves or closes.
fn release_member_tasks(connection: &Connection, team: &str, owner: &str) -> Result<()> {
    let mut store = read_tasks(connection, team)?;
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
        write_tasks(connection, team, &store)?;
    }
    Ok(())
}

/// Reset work assigned to a member whose registration has expired or been removed.
fn reclaim_orphaned_tasks(
    connection: &Connection,
    team: &str,
    store: &mut TaskStore,
) -> Result<bool> {
    let has_roster: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM team_rosters WHERE team = ?1)",
        [team],
        |row| row.get(0),
    )?;
    if !has_roster {
        return Ok(false);
    }
    if !store
        .tasks
        .iter()
        .any(|task| task.status == "in_progress" && task.owner.is_some())
    {
        return Ok(false);
    }
    let live_ids = list_members(connection, team)?
        .into_iter()
        .map(|stored| stored.session.id)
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
    dispatch: Option<TeamDispatch>,
) -> Result<TeamTask> {
    if let Some(status) = status
        && !TASK_STATUSES.contains(&status)
    {
        bail!("unknown team task status {status:?}");
    }
    let (path, team) = team_storage(root);
    let mut connection = state::open(&path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut store = read_tasks(&transaction, team)?;
    let task = store
        .tasks
        .iter_mut()
        .find(|task| task.id == id)
        .with_context(|| format!("team task {id:?} was not found"))?;
    if let Some(dispatch) = dispatch {
        if task.owner.as_deref() != Some(dispatch.owner.as_str()) {
            if task.owner.is_none() {
                bail!(
                    "team task {id:?} is unowned. Linking requires prior ownership. team_task_claim takes an available task in a separate call"
                );
            }
            bail!(
                "only the current owner of team task {id:?} can link their delegated work. team_task_list shows the owner"
            );
        }
        if !task
            .dispatches
            .iter()
            .any(|link| link.reference == dispatch.reference && link.owner == dispatch.owner)
        {
            task.dispatches.push(dispatch);
        }
    }
    if let Some(status) = status {
        task.status = status.to_owned();
        if status == "pending" && owner.is_none() {
            task.owner = None;
        }
    }
    if let Some(owner) = owner {
        if !is_live_member(&transaction, team, owner)? {
            bail!(
                "team session {owner:?} is not online. team_session_list shows other members' IDs. team_task_claim takes an available task for this session"
            );
        }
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
    write_tasks(&transaction, team, &store)?;
    transaction.commit()?;
    Ok(task)
}

pub(crate) fn claim_task(root: &Path, id: &str, owner: &str) -> Result<TeamTask> {
    let (path, team) = team_storage(root);
    let mut connection = state::open(&path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut store = read_tasks(&transaction, team)?;
    if reclaim_orphaned_tasks(&transaction, team, &mut store)? {
        write_tasks(&transaction, team, &store)?;
    }
    let completed = store
        .tasks
        .iter()
        .filter(|task| task.status == "completed")
        .map(|task| task.id.clone())
        .collect::<std::collections::HashSet<_>>();
    let Some(task) = store.tasks.iter_mut().find(|task| task.id == id) else {
        transaction.commit()?;
        bail!("team task {id:?} was not found");
    };
    if task.owner.is_some() {
        transaction.commit()?;
        bail!("team task {id:?} is already owned by {:?}", task.owner);
    }
    if task.status != "pending" {
        transaction.commit()?;
        bail!("team task {id:?} is {:?}, not pending", task.status);
    }
    if let Some(dependency) = task
        .depends_on
        .iter()
        .find(|dependency| !completed.contains(*dependency))
    {
        transaction.commit()?;
        bail!("team task {id:?} is blocked by {dependency:?}");
    }
    task.owner = Some(owner.to_owned());
    task.status = "in_progress".to_owned();
    task.updated_at = now();
    let task = task.clone();
    write_tasks(&transaction, team, &store)?;
    transaction.commit()?;
    Ok(task)
}

pub(crate) fn list_tasks(root: &Path) -> Result<Vec<TeamTask>> {
    let (path, team) = team_storage(root);
    let mut connection = state::open(&path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut store = read_tasks(&transaction, team)?;
    if reclaim_orphaned_tasks(&transaction, team, &mut store)? {
        write_tasks(&transaction, team, &store)?;
    }
    transaction.commit()?;
    Ok(store.tasks)
}
