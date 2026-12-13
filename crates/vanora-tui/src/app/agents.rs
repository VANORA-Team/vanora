//! The agents a session orchestrates, as the sidebar and the agent page show them: the entries,
//! the selection that stays on an agent while the list changes under it, the history the page
//! reads of each agent and team session, and what a reader does with them — open one, step
//! through what it did, steer it, queue a follow-up for it, or stop a run.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use vanora_core::runtime::{
    SubagentHistoryEntry, SubagentHistoryPage, SubagentStepStatus, TeamSessionHistory,
};

use super::*;

/// What one sidebar entry, and the agent page, stand for. The selection keeps its key, so it
/// stays on the same agent while runs start, progress and end around it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum AgentKey {
    /// A run: one delegated agent, or a batch or chain of them.
    Run(String),
    /// One agent of a run with several, by its index in the run.
    Step { task_id: String, index: usize },
    /// A background workflow run.
    Workflow(String),
    /// A background shell process started by `bash`.
    Process(String),
    /// Another session registered with the team, by its session ID.
    Team(String),
}

impl AgentKey {
    /// The run this entry belongs to, which is what steering and stopping act on.
    pub(crate) fn task_id(&self) -> Option<&str> {
        match self {
            Self::Run(task_id) | Self::Step { task_id, .. } => Some(task_id),
            Self::Workflow(_) | Self::Process(_) | Self::Team(_) => None,
        }
    }
}

/// One entry of the agent page the reader can move to and open: something an agent did, an agent
/// of the run the page shows, or a run the workflow the page shows started.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum PageEntry {
    /// An entry of the agent's history, by its place in it.
    History(u64),
    /// An agent of the run the page shows, by its index.
    Agent(usize),
    /// A run the workflow the page shows started.
    Run(String),
}

/// What the tab holds of one agent's history.
#[derive(Clone, Debug, Default)]
pub(crate) struct AgentHistory {
    /// The revision the held entries reach; the next read asks for the changes after it.
    pub(crate) revision: u64,
    /// How many entries the history dropped from its front to stay bounded.
    pub(crate) dropped: u64,
    /// The entries read so far, in order.
    pub(crate) entries: Vec<SubagentHistoryEntry>,
    /// Whether a page has arrived; until one does, the page shows the run's summary.
    pub(crate) loaded: bool,
    /// More changes wait than the last page carried.
    pub(crate) more: bool,
    /// When the read still due was asked for.
    pub(crate) pending_since: Option<Instant>,
    /// When the last read was asked for.
    pub(crate) last_request: Option<Instant>,
    /// Why the last read failed.
    pub(crate) error: Option<String>,
}

impl AgentHistory {
    /// Take in a page: drop what the history dropped, and add or replace what changed.
    pub(crate) fn apply(&mut self, page: SubagentHistoryPage) {
        self.entries.retain(|entry| entry.seq >= page.first_seq);
        for entry in page.entries {
            match self
                .entries
                .binary_search_by_key(&entry.seq, |held| held.seq)
            {
                Ok(index) => self.entries[index] = entry,
                Err(index) => self.entries.insert(index, entry),
            }
        }
        self.revision = page.revision;
        self.dropped = page.dropped;
        self.more = page.more;
        self.loaded = true;
        self.pending_since = None;
        self.error = None;
    }
}

/// What the tab holds of a team session's conversation, read as a history.
#[derive(Clone, Debug, Default)]
pub(crate) struct TeamHistoryRead {
    /// The entries read, and the conversation's revision they reach.
    pub(crate) history: AgentHistory,
    /// Messages on the session's active branch.
    pub(crate) messages: usize,
    /// Whether earlier parts of the conversation were left out.
    pub(crate) earlier: bool,
}

/// How often the page reads a working agent's history when nothing says it changed: a running
/// command's output reaches the run list at a slower pace than it reaches the history.
const HISTORY_POLL: Duration = Duration::from_secs(1);

/// How long a read may go unanswered before the page asks again.
const HISTORY_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the page waits after a failed read before it tries again.
const HISTORY_RETRY: Duration = Duration::from_secs(10);

/// The agent page's state: the entry the reader moved to, what they opened, and where the last
/// frame put each entry.
#[derive(Clone, Debug, Default)]
pub(crate) struct AgentPageState {
    pub(crate) focus: Option<PageEntry>,
    /// The entries the reader opened or closed against [`AgentPageState::expand_all`].
    pub(crate) toggled: HashSet<PageEntry>,
    /// Every entry opened at once.
    pub(crate) expand_all: bool,
    /// Keep the window's top row through the next frame even at the end of the page, so an entry
    /// the reader opened or closed grows or shrinks in place.
    pub(crate) keep_top: bool,
    /// Bring the focused entry into view once the next frame has laid the page out.
    pub(crate) reveal: bool,
    /// The last frame's page.
    pub(crate) layout: AgentPageFrame,
}

impl AgentPageState {
    pub(crate) fn is_expanded(&self, entry: &PageEntry) -> bool {
        self.expand_all != self.toggled.contains(entry)
    }
}

/// Only the view belongs to the tab. The session keeps receiving updates for all of its runs.
#[derive(Default)]
pub(crate) struct AgentTab {
    pub(crate) title: String,
    page: AgentPageState,
    scroll: usize,
    steer: Option<SubagentSteer>,
    draft: AgentDraft,
}

/// The agent's message and the session's prompt can both be unfinished at the same time.
#[derive(Default)]
struct AgentDraft {
    prompt: String,
    cursor: usize,
    pastes: BTreeMap<u64, Arc<str>>,
    paste_counter: u64,
    undo: Vec<PromptSnapshot>,
    redo: Vec<PromptSnapshot>,
    history_index: Option<usize>,
    history_draft: Option<PromptHistoryDraft>,
    images: Vec<RawImageContent>,
    image_bytes: usize,
}

/// Where a frame painted the agent page: the page it showed, its document rows, the rows of its
/// window, and the document rows each entry covers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct AgentPageFrame {
    pub(crate) view: Option<AgentKey>,
    /// Document rows, the rows above the page included.
    pub(crate) total: usize,
    /// Rows of the window the page scrolls in.
    pub(crate) rows: usize,
    /// The screen row the window's first row paints on.
    pub(crate) first_screen_row: u16,
    /// Each entry with its first document row and the row after its last.
    pub(crate) entries: Vec<(PageEntry, usize, usize)>,
}

impl AgentPageFrame {
    /// The furthest the window scrolls from the end, and the document row it shows first at
    /// `offset` rows from the end.
    fn window_top(&self, offset: usize) -> usize {
        let max = self.total.saturating_sub(self.rows.max(1));
        max - offset.min(max)
    }
}

/// Where the composer sends the next message instead of the session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SubagentSteer {
    pub(crate) target: SteerTarget,
    /// The run's or the session's name in the composer and the status line.
    pub(crate) label: String,
    /// Queue the message for when the agents would stop, instead of steering them now.
    pub(crate) follow_up: bool,
}

/// What a message typed for the agents goes to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SteerTarget {
    /// A subagent run, by its task ID.
    Run(String),
    /// A team session, by its session ID, through the team's mailbox.
    Team(String),
}

/// How long a first stop key waits for the second one that stops the run.
pub(crate) const STOP_CONFIRM_WINDOW: Duration = Duration::from_secs(3);

/// How quickly a second click on the same entry must follow to open it.
const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(400);

/// Whether a run is still going, which is when it can be steered or stopped.
pub(crate) fn run_is_active(status: BackgroundSubagentStatus) -> bool {
    matches!(
        status,
        BackgroundSubagentStatus::Running | BackgroundSubagentStatus::Cancelling
    )
}

/// The runs in sidebar order, newest first. The order does not follow status, so a run that
/// finishes stays where the reader last saw it.
pub(crate) fn ordered_runs(
    runs: &[BackgroundSubagentSnapshot],
) -> Vec<&BackgroundSubagentSnapshot> {
    let mut ordered = runs.iter().collect::<Vec<_>>();
    ordered.sort_by(|left, right| {
        right
            .started_at_ms
            .cmp(&left.started_at_ms)
            .then_with(|| right.task_id.cmp(&left.task_id))
    });
    ordered
}

/// A run's name: its single agent and the first line of its task, or for a batch or chain the
/// first task and how many agents run it.
pub(crate) fn run_title(run: &BackgroundSubagentSnapshot) -> String {
    match run.steps.as_slice() {
        [] => run.kind.run_label().to_owned(),
        [step] => {
            let task = crate::task_label(&step.prompt);
            if task.is_empty() {
                step.agent.clone()
            } else {
                format!("{}: {task}", step.agent)
            }
        }
        steps => {
            let task = crate::task_label(&steps[0].prompt);
            if task.is_empty() {
                format!("{} {} agents", run.kind.run_label(), steps.len())
            } else {
                format!("{} {} agents: {task}", run.kind.run_label(), steps.len())
            }
        }
    }
}

/// The workflow runs in sidebar order, newest first.
pub(crate) fn ordered_workflow_runs(runs: &[WorkflowRunSnapshot]) -> Vec<&WorkflowRunSnapshot> {
    let mut ordered = runs.iter().collect::<Vec<_>>();
    ordered.sort_by(|left, right| {
        right
            .started_at_ms
            .cmp(&left.started_at_ms)
            .then_with(|| left.id.cmp(&right.id))
    });
    ordered
}

/// A workflow run's human-readable name: its explicit title when set, otherwise `Workflow` (or
/// `Workflow 1`, `Workflow 2`, … in start order when several untitled workflows are listed).
pub(crate) fn workflow_title(app: &App, workflow: &WorkflowRunSnapshot) -> String {
    if let Some(title) = workflow
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
    {
        return sanitize_single_line(title);
    }
    let mut untitled = app
        .workflow_runs
        .iter()
        .filter(|candidate| {
            candidate
                .title
                .as_deref()
                .is_none_or(|title| title.trim().is_empty())
        })
        .collect::<Vec<_>>();
    if untitled.len() <= 1 {
        return "Workflow".to_owned();
    }
    untitled.sort_by(|left, right| {
        left.started_at_ms
            .cmp(&right.started_at_ms)
            .then_with(|| left.id.cmp(&right.id))
    });
    match untitled
        .iter()
        .position(|candidate| candidate.id == workflow.id)
    {
        Some(index) => format!("Workflow {}", index + 1),
        None => "Workflow".to_owned(),
    }
}

/// A human-readable note saying which workflow started `run`, without exposing its internal run
/// ID.
pub(crate) fn run_origin_label(app: &App, run: &BackgroundSubagentSnapshot) -> Option<String> {
    run.origin.as_deref()?;
    Some(match run_workflow(app, run) {
        Some(workflow)
            if workflow
                .title
                .as_deref()
                .is_some_and(|title| !title.trim().is_empty()) =>
        {
            format!("started by workflow · {}", workflow_title(app, workflow))
        }
        Some(workflow) => format!("started by {}", workflow_title(app, workflow)),
        None => "started by a workflow".to_owned(),
    })
}

/// The listed workflow run whose script started `run`, under which the sidebar lists it.
pub(crate) fn run_workflow<'a>(
    app: &'a App,
    run: &BackgroundSubagentSnapshot,
) -> Option<&'a WorkflowRunSnapshot> {
    let origin = run.origin.as_deref()?;
    app.workflow_runs
        .iter()
        .find(|workflow| workflow.id == origin)
}

/// The subagent runs that workflow `id` started, newest first.
pub(crate) fn workflow_child_runs<'a>(
    app: &'a App,
    id: &str,
) -> Vec<&'a BackgroundSubagentSnapshot> {
    ordered_runs(&app.subagent_runs)
        .into_iter()
        .filter(|run| run.origin.as_deref() == Some(id))
        .collect()
}

/// A background shell process's human-readable label.
pub(crate) fn process_title(process: &BackgroundProcessSnapshot) -> String {
    let label = crate::task_label(&process.command);
    if label.is_empty() {
        format!("bash ({})", process.session_id)
    } else {
        format!("bash: {label}")
    }
}

/// One entry of the sidebar's menu: a run on its own, or a workflow run with the runs its script
/// started. Background shell processes are not agents, so the menu leaves them out.
pub(crate) enum MenuItem<'a> {
    Run(&'a BackgroundSubagentSnapshot),
    Workflow(&'a WorkflowRunSnapshot, Vec<&'a BackgroundSubagentSnapshot>),
}

/// What the sidebar lists, by section: the work still going, then the team, then what finished.
/// Each section keeps its entries newest first.
#[derive(Default)]
pub(crate) struct SidebarMenu<'a> {
    pub(crate) running: Vec<MenuItem<'a>>,
    pub(crate) finished: Vec<MenuItem<'a>>,
}

impl SidebarMenu<'_> {
    pub(crate) fn is_empty(&self) -> bool {
        self.running.is_empty() && self.finished.is_empty()
    }
}

/// The sidebar's menu for `app`. A run a listed workflow started goes under the workflow, and a
/// workflow stays active while its run is queued or running.
pub(crate) fn sidebar_menu(app: &App) -> SidebarMenu<'_> {
    let mut menu = SidebarMenu::default();
    for run in ordered_runs(&app.subagent_runs) {
        if run_workflow(app, run).is_some() {
            continue;
        }
        if run_is_active(run.status) {
            menu.running.push(MenuItem::Run(run));
        } else {
            menu.finished.push(MenuItem::Run(run));
        }
    }
    for workflow in ordered_workflow_runs(&app.workflow_runs) {
        let item = MenuItem::Workflow(workflow, workflow_child_runs(app, &workflow.id));
        if workflow.is_active() {
            menu.running.push(item);
        } else {
            menu.finished.push(item);
        }
    }
    menu
}

/// The entries `item` lists, in order. A run still going lists the agents of a run with several;
/// a finished one is one entry, whose page lists them.
fn push_item_keys(keys: &mut Vec<AgentKey>, item: &MenuItem<'_>) {
    let push_run = |keys: &mut Vec<AgentKey>, run: &BackgroundSubagentSnapshot| {
        keys.push(AgentKey::Run(run.task_id.clone()));
        if run.steps.len() > 1 && run_is_active(run.status) {
            keys.extend((0..run.steps.len()).map(|index| AgentKey::Step {
                task_id: run.task_id.clone(),
                index,
            }));
        }
    };
    match item {
        MenuItem::Run(run) => push_run(keys, run),
        MenuItem::Workflow(cell, runs) => {
            keys.push(AgentKey::Workflow(cell.id.clone()));
            for run in runs {
                push_run(keys, run);
            }
        }
    }
}

/// The sidebar entries in the order it lists them: the work still going, the team's other
/// members, then what finished.
pub(crate) fn agent_keys(app: &App) -> Vec<AgentKey> {
    let menu = sidebar_menu(app);
    let mut keys = Vec::new();
    for item in &menu.running {
        push_item_keys(&mut keys, item);
    }
    keys.extend(
        app.team_sessions
            .iter()
            .map(|session| AgentKey::Team(session.id.clone())),
    );
    for item in &menu.finished {
        push_item_keys(&mut keys, item);
    }
    keys
}

/// The directory name of `workspace`, for labeling a session or its location.
pub(crate) fn workspace_dir_name(workspace: &str) -> Option<String> {
    let trimmed = workspace.trim();
    if trimmed.is_empty() {
        return None;
    }
    let name = std::path::Path::new(trimmed)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| trimmed.to_owned());
    Some(name)
}

/// Whether `session` carries an explicit human name or first-message title.
pub(crate) fn team_session_has_name_or_title(session: &vanora_core::runtime::TeamSession) -> bool {
    session
        .name
        .as_deref()
        .is_some_and(|name| !name.trim().is_empty())
        || session
            .title
            .as_deref()
            .is_some_and(|title| !title.trim().is_empty())
}

/// A team session's human-readable name: its name, else the start of its first message, else its
/// workspace directory name, else a generic label (never a raw session UUID).
pub(crate) fn team_session_label(session: &vanora_core::runtime::TeamSession) -> String {
    session
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .or_else(|| {
            session
                .title
                .as_deref()
                .map(str::trim)
                .filter(|title| !title.is_empty())
        })
        .map(str::to_owned)
        .or_else(|| session.workspace.as_deref().and_then(workspace_dir_name))
        .unwrap_or_else(|| "Unnamed session".to_owned())
}

/// Who owns a board task, as a person reads it: `you` for this session, a teammate's readable
/// label, or a generic fallback when only a raw UUID is recorded.
pub(crate) fn team_task_owner_label(app: &App, owner: &str) -> String {
    if app.team_member.as_deref() == Some(owner) {
        return "you".to_owned();
    }
    if let Some(session) = app
        .team_sessions
        .iter()
        .find(|session| session.id == owner || session.name.as_deref() == Some(owner))
    {
        return team_session_label(session);
    }
    if uuid::Uuid::parse_str(owner).is_ok() {
        return "teammate".to_owned();
    }
    sanitize_single_line(owner)
}

/// What a waiting board task waits on, using the dependency task's title instead of its ID.
pub(crate) fn team_task_dependency_label(
    tasks: &[vanora_core::runtime::TeamTask],
    depends_on: &[String],
) -> String {
    let blocking = depends_on
        .iter()
        .filter(|id| {
            !tasks
                .iter()
                .any(|task| &task.id == *id && task.status == "completed")
        })
        .collect::<Vec<_>>();
    let targets = if blocking.is_empty() {
        depends_on.iter().collect::<Vec<_>>()
    } else {
        blocking
    };
    match targets.as_slice() {
        [] => "waiting".to_owned(),
        [only] => tasks
            .iter()
            .find(|task| &task.id == *only)
            .map(|task| format!("after {}", sanitize_single_line(&task.title)))
            .unwrap_or_else(|| "waiting".to_owned()),
        many => format!("waiting on {} tasks", many.len()),
    }
}

/// How often the agent page reads an open team session again; it saves its conversation as it
/// goes, at message boundaries.
const TEAM_HISTORY_POLL: Duration = Duration::from_secs(3);

/// How often the sidebar lists the workflow runs again while one of them runs.
const WORKFLOW_POLL: Duration = Duration::from_secs(1);

/// How often the tab reads background shell processes again while one of them runs.
const PROCESS_POLL: Duration = Duration::from_secs(1);

/// How often the sidebar refreshes team sessions and board tasks while joined to a team.
const TEAM_POLL: Duration = Duration::from_secs(3);

impl App {
    pub(crate) fn subagent_run(&self, task_id: &str) -> Option<&BackgroundSubagentSnapshot> {
        self.subagent_runs.iter().find(|run| run.task_id == task_id)
    }

    pub(crate) fn background_process(
        &self,
        session_id: &str,
    ) -> Option<&BackgroundProcessSnapshot> {
        self.background_processes
            .iter()
            .find(|process| process.session_id == session_id)
    }

    pub(crate) fn apply_workflow_runs(&mut self, runs: Vec<WorkflowRunSnapshot>) {
        if let Some((armed, _)) = &self.stop_armed
            && let Some(run_id) = armed.strip_prefix("wf:")
            && !runs.iter().any(|run| run.id == run_id && run.is_active())
        {
            self.stop_armed = None;
        }
        self.transcript.sync_workflow_runs(&runs);
        self.workflow_runs = runs;
    }

    pub(crate) fn apply_background_processes(&mut self, processes: Vec<BackgroundProcessSnapshot>) {
        let was_running = self
            .background_processes
            .iter()
            .filter(|process| process.is_running())
            .map(|process| process.session_id.clone())
            .collect::<HashSet<_>>();
        for process in &processes {
            if !process.is_running() && was_running.contains(&process.session_id) {
                let viewing = self.agent_view.as_ref()
                    == Some(&AgentKey::Process(process.session_id.clone()));
                if !viewing {
                    self.unread_processes.insert(process.session_id.clone());
                }
                self.status = format!(
                    "Background {} {}",
                    sanitize_single_line(&process_title(process)),
                    if process.is_failed() {
                        "failed"
                    } else {
                        "finished"
                    }
                );
            }
        }
        if let Some((armed, _)) = &self.stop_armed
            && let Some(session_id) = armed.strip_prefix("proc:")
            && !processes
                .iter()
                .any(|process| process.session_id == session_id && process.is_running())
        {
            self.stop_armed = None;
        }
        self.transcript.sync_background_processes(&processes);
        self.background_processes = processes;
    }

    /// Whether `key` still names an entry.
    pub(crate) fn agent_exists(&self, key: &AgentKey) -> bool {
        match key {
            AgentKey::Run(task_id) => self.subagent_run(task_id).is_some(),
            AgentKey::Step { task_id, index } => self
                .subagent_run(task_id)
                .is_some_and(|run| *index < run.steps.len()),
            AgentKey::Workflow(id) => self.workflow_runs.iter().any(|run| &run.id == id),
            AgentKey::Process(id) => self.background_process(id).is_some(),
            AgentKey::Team(id) => self.team_sessions.iter().any(|session| &session.id == id),
        }
    }

    pub(crate) fn team_session(&self, id: &str) -> Option<&vanora_core::runtime::TeamSession> {
        self.team_sessions.iter().find(|session| session.id == id)
    }

    /// Take in the team as the session reads it: its name, its other members and its board. A
    /// page open on a member that left closes, the way a page on a dropped run does.
    pub(crate) fn apply_team_snapshot(&mut self, team: vanora_core::runtime::TeamSnapshot) {
        self.team_name = team.team;
        self.team_member = team.member;
        self.team_sessions = team.sessions;
        self.team_tasks = team.tasks;
        if matches!(&self.agent_view, Some(AgentKey::Team(id)) if self.team_session(id).is_none()) {
            self.blur_agents();
            self.status = "That team session left the team".to_owned();
        }
        self.agent_tabs.retain(|key, _| {
            !matches!(key, AgentKey::Team(id) if !self.team_sessions.iter().any(|s| s.id == *id))
        });
    }

    /// The selected entry, or the first one when the selection is gone or was never made.
    pub(crate) fn selected_agent(&self) -> Option<AgentKey> {
        self.sidebar_selection
            .clone()
            .filter(|key| self.agent_exists(key))
            .or_else(|| agent_keys(self).into_iter().next())
    }

    /// Move the selection `step` entries, stopping at either end.
    pub(crate) fn move_agent_selection(&mut self, step: isize) {
        let keys = agent_keys(self);
        if keys.is_empty() {
            return;
        }
        let current = self
            .selected_agent()
            .and_then(|key| keys.iter().position(|candidate| candidate == &key))
            .unwrap_or(0);
        let next = (current as isize + step).clamp(0, keys.len() as isize - 1) as usize;
        let key = keys[next].clone();
        if self.agent_view.is_some() {
            self.open_agent(key);
        } else {
            self.select_agent(key);
        }
    }

    pub(crate) fn select_agent(&mut self, key: AgentKey) {
        if let Some(task_id) = key.task_id() {
            self.unread_subagent_runs.remove(task_id);
        } else if let AgentKey::Process(session_id) = &key {
            self.unread_processes.remove(session_id);
        }
        self.sidebar_selection = Some(key);
    }

    /// Give the sidebar the keys, opening it when it was closed, and refresh the workflows and
    /// team sessions it lists, and the background processes it tracks.
    pub(crate) fn focus_agents(&mut self) -> Option<Action> {
        self.sidebar_dismissed = false;
        self.sidebar_forced = true;
        self.sidebar_focused = true;
        if self.sidebar_selection.is_none() {
            self.sidebar_selection = self.selected_agent();
        }
        self.status = agents_status(self);
        self.processes_stale = true;
        self.team_stale = true;
        Some(Action::Subagent(SessionSettingRequest::Workflows))
    }

    /// Whether screen row `row` is in the agent page's window, as the last frame painted it.
    pub(crate) fn agent_page_contains(&self, row: u16) -> bool {
        let layout = &self.agent_page.layout;
        self.agent_view.is_some()
            && layout.view.is_some()
            && row
                .checked_sub(layout.first_screen_row)
                .is_some_and(|offset| usize::from(offset) < layout.rows)
    }

    /// A left press at screen row `row`, on the sidebar when `on_sidebar`. The sidebar keeps the
    /// keys only while the reader works in it or in the agent page it opened: a press anywhere
    /// else, the editor included, returns to the session. Returns whether it did.
    pub(crate) fn press_outside_agents(&mut self, on_sidebar: bool, row: u16) -> bool {
        if !self.sidebar_focused || on_sidebar || self.agent_page_contains(row) {
            return false;
        }
        self.blur_agents();
        self.status = "Sidebar unfocused · Ctrl+B to return".to_owned();
        true
    }

    /// Return to the session without closing the agent tab.
    pub(crate) fn blur_agents(&mut self) {
        self.sidebar_focused = false;
        if let Some(key) = self.agent_view.take() {
            self.swap_agent_view(&key);
            self.status = "Returned to session".to_owned();
        }
    }

    /// The selected tab lends its draft to the composer and holds the session's draft until
    /// the reader returns. A queue recovery still belongs to the session while a tab is open.
    pub(super) fn swap_agent_draft(&mut self, key: &AgentKey) {
        use std::mem::swap;
        let draft = &mut self.agent_tabs[key].draft;
        swap(&mut self.prompt, &mut draft.prompt);
        swap(&mut self.cursor, &mut draft.cursor);
        swap(&mut self.prompt_pastes, &mut draft.pastes);
        swap(&mut self.prompt_paste_counter, &mut draft.paste_counter);
        swap(&mut self.prompt_undo, &mut draft.undo);
        swap(&mut self.prompt_redo, &mut draft.redo);
        swap(&mut self.prompt_history_index, &mut draft.history_index);
        swap(&mut self.prompt_history_draft, &mut draft.history_draft);
        swap(&mut self.pending_images, &mut draft.images);
        swap(&mut self.pending_image_source_bytes, &mut draft.image_bytes);
    }

    fn swap_agent_view(&mut self, key: &AgentKey) {
        invalidate_clipboard_focus(self);
        self.feedback_focused = false;
        self.cancel_prompt_autocomplete();
        self.reset_prompt_action();
        self.prompt_vertical_column = None;
        self.last_prompt_edit_was_word = false;
        self.prompt_selection = None;
        self.prompt_jump = None;
        self.swap_agent_draft(key);
        let tab = &mut self.agent_tabs[key];
        std::mem::swap(&mut self.subagent_steer, &mut tab.steer);
        std::mem::swap(&mut self.agent_page, &mut tab.page);
        std::mem::swap(
            &mut self.sidebar_preview_scroll_from_bottom,
            &mut tab.scroll,
        );
    }

    fn agent_tab_title(&self, key: &AgentKey) -> String {
        let title = match key {
            AgentKey::Run(id) => self.subagent_run(id).map(run_title),
            AgentKey::Step { task_id, index } => self
                .subagent_run(task_id)
                .and_then(|run| run.steps.get(*index))
                .map(|step| step.agent.clone()),
            AgentKey::Workflow(id) => self
                .workflow_runs
                .iter()
                .find(|run| run.id == *id)
                .map(|run| workflow_title(self, run)),
            AgentKey::Process(id) => self.background_process(id).map(process_title),
            AgentKey::Team(id) => self.team_session(id).map(team_session_label),
        };
        sanitize_single_line(title.as_deref().unwrap_or("Agent"))
    }

    /// Open a sidebar entry immediately after the session's other tabs, or resume its own view.
    pub(crate) fn open_agent(&mut self, key: AgentKey) {
        self.select_agent(key.clone());
        if self.agent_view.as_ref() != Some(&key) {
            self.blur_agents();
            let title = self.agent_tab_title(&key);
            self.agent_tabs.entry(key.clone()).or_default().title = title;
            self.swap_agent_view(&key);
            self.agent_view = Some(key);
        }
        self.sidebar_dismissed = false;
        self.sidebar_focused = self.subagent_steer.is_none();
        self.status = page_status(self);
    }

    /// Closing a view never stops the session or its running work.
    pub(crate) fn close_agent_tab(&mut self, key: &AgentKey) {
        if self.agent_view.as_ref() == Some(key) {
            self.blur_agents();
        }
        self.agent_tabs.shift_remove(key);
    }

    /// The page above `view` and the entry `view` is on it: a run's overview above one of its
    /// agents, and the workflow that started a run above the run.
    fn parent_page(&self, view: &AgentKey) -> Option<(AgentKey, PageEntry)> {
        match view {
            AgentKey::Step { task_id, index } => {
                Some((AgentKey::Run(task_id.clone()), PageEntry::Agent(*index)))
            }
            AgentKey::Run(task_id) => {
                let workflow = run_workflow(self, self.subagent_run(task_id)?)?;
                Some((
                    AgentKey::Workflow(workflow.id.clone()),
                    PageEntry::Run(task_id.clone()),
                ))
            }
            AgentKey::Workflow(_) | AgentKey::Process(_) | AgentKey::Team(_) => None,
        }
    }

    /// Return to the parent entry or the session's sidebar, keeping the tab open.
    fn leave_agent_page(&mut self, view: &AgentKey) {
        if let Some((parent, entry)) = self.parent_page(view) {
            self.open_agent(parent);
            self.agent_page.focus = Some(entry);
            self.agent_page.reveal = true;
            return;
        }
        self.blur_agents();
        self.sidebar_focused = self.subagent_steer.is_none();
        self.status = agents_status(self);
    }

    /// The agent whose history the page shows: the agent of a run of one, or one agent of a run
    /// of several.
    pub(crate) fn viewed_history(&self) -> Option<(String, usize)> {
        match self.agent_view.as_ref()? {
            AgentKey::Run(task_id) => {
                let run = self.subagent_run(task_id)?;
                (run.steps.len() == 1).then(|| (task_id.clone(), 0))
            }
            AgentKey::Step { task_id, index } => Some((task_id.clone(), *index)),
            AgentKey::Workflow(_) | AgentKey::Process(_) | AgentKey::Team(_) => None,
        }
    }

    /// The history the page shows, as far as the tab has read it.
    pub(crate) fn viewed_agent_history(&self) -> Option<&AgentHistory> {
        let key = self.viewed_history()?;
        self.agent_histories.get(&key)
    }

    /// The agent an entry's inline preview shows: a run's one agent, or one agent of a run with
    /// several. A run of several agents, a workflow and a team session have none.
    pub(crate) fn preview_agent(&self, key: &AgentKey) -> Option<(String, usize)> {
        match key {
            AgentKey::Run(task_id) => {
                let run = self.subagent_run(task_id)?;
                (run.steps.len() == 1).then(|| (task_id.clone(), 0))
            }
            AgentKey::Step { task_id, index } => self
                .subagent_run(task_id)
                .is_some_and(|run| *index < run.steps.len())
                .then(|| (task_id.clone(), *index)),
            AgentKey::Workflow(_) | AgentKey::Process(_) | AgentKey::Team(_) => None,
        }
    }

    /// Whether the sidebar shows `key`'s conversation inline under it.
    pub(crate) fn preview_open(&self, key: &AgentKey) -> bool {
        self.preview_agent(key)
            .is_some_and(|agent| self.sidebar_previews.contains(&agent))
    }

    /// Show or hide `key`'s conversation inline in the sidebar. Its page still opens it whole.
    pub(crate) fn toggle_sidebar_preview(&mut self, key: &AgentKey) {
        let Some(agent) = self.preview_agent(key) else {
            self.status = match key {
                AgentKey::Run(_) => "Expand one of its agents, or ⏎ to open the run".to_owned(),
                _ => "⏎ opens it".to_owned(),
            };
            return;
        };
        if !self.sidebar_previews.remove(&agent) {
            self.sidebar_previews.insert(agent);
        }
    }

    /// The read of an agent's history the page or an open preview needs now, if any: its first
    /// read, the changes the run list says it has, the rest of a long one, or another look at a
    /// working agent, whose running output reaches the run list only now and then. The page's
    /// agent comes first.
    pub(crate) fn agent_history_request(&mut self, now: Instant) -> Option<SessionSettingRequest> {
        let mut agents = self.viewed_history().into_iter().collect::<Vec<_>>();
        let mut previews = self.sidebar_previews.iter().cloned().collect::<Vec<_>>();
        previews.sort();
        agents.extend(previews);
        agents
            .into_iter()
            .find_map(|(task_id, step)| self.history_request_for(task_id, step, now))
    }

    /// The read of agent `step` of run `task_id`'s history due now, if any.
    fn history_request_for(
        &mut self,
        task_id: String,
        step: usize,
        now: Instant,
    ) -> Option<SessionSettingRequest> {
        let snapshot = self.subagent_run(&task_id)?.steps.get(step)?;
        let (status, revision) = (snapshot.status, snapshot.history_revision);
        let history = self
            .agent_histories
            .entry((task_id.clone(), step))
            .or_default();
        if history
            .pending_since
            .is_some_and(|since| now.duration_since(since) < HISTORY_TIMEOUT)
        {
            return None;
        }
        let since_last = history.last_request.map(|at| now.duration_since(at));
        let due = if history.error.is_some() {
            since_last.is_none_or(|elapsed| elapsed >= HISTORY_RETRY)
        } else {
            !history.loaded
                || history.more
                || revision > history.revision
                || (status == SubagentStepStatus::Running
                    && since_last.is_none_or(|elapsed| elapsed >= HISTORY_POLL))
        };
        if !due {
            return None;
        }
        history.pending_since = Some(now);
        history.last_request = Some(now);
        Some(SessionSettingRequest::SubagentHistory {
            task_id,
            step,
            after: history.loaded.then_some(history.revision),
        })
    }

    /// Take in a page of an agent's history, or why it could not be read.
    pub(crate) fn apply_agent_history(
        &mut self,
        task_id: String,
        step: usize,
        result: Result<SubagentHistoryPage, String>,
    ) {
        let history = self.agent_histories.entry((task_id, step)).or_default();
        match result {
            Ok(page) => history.apply(page),
            Err(error) => {
                history.pending_since = None;
                history.error = Some(error);
            }
        }
    }

    /// Forget the histories of runs the session no longer lists.
    pub(crate) fn prune_agent_histories(&mut self) {
        let runs = &self.subagent_runs;
        self.agent_histories
            .retain(|(task_id, _), _| runs.iter().any(|run| &run.task_id == task_id));
        self.sidebar_previews
            .retain(|(task_id, _)| runs.iter().any(|run| &run.task_id == task_id));
    }

    /// Whether the sidebar should list the workflow cells again now: the agent's workflow tool ran,
    /// a run names an unlisted cell, or a workflow is launching, queued or running.
    pub(crate) fn workflows_due(&mut self, now: Instant) -> bool {
        let unknown = self
            .subagent_runs
            .iter()
            .filter_map(|run| run.origin.clone())
            .filter(|origin| !self.workflow_runs.iter().any(|run| &run.id == origin))
            .filter(|origin| !self.requested_run_origins.contains(origin))
            .collect::<Vec<_>>();
        let active = self.has_active_workflows();
        let polled = active
            && self
                .workflows_requested_at
                .is_none_or(|at| now.duration_since(at) >= WORKFLOW_POLL);
        let due = std::mem::take(&mut self.workflows_stale) || !unknown.is_empty() || polled;
        self.requested_run_origins.extend(unknown);
        if due {
            self.workflows_requested_at = Some(now);
        }
        due
    }

    pub(crate) fn has_active_workflows(&self) -> bool {
        !self.workflow_launches.is_empty() || self.workflow_runs.iter().any(|run| run.is_active())
    }

    pub(crate) fn has_active_processes(&self) -> bool {
        self.background_processes
            .iter()
            .any(BackgroundProcessSnapshot::is_running)
    }

    /// Whether the tab should read background shell processes again now.
    pub(crate) fn processes_due(&mut self, now: Instant) -> bool {
        let polled = self.has_active_processes()
            && self
                .processes_requested_at
                .is_none_or(|at| now.duration_since(at) >= PROCESS_POLL);
        let due = std::mem::take(&mut self.processes_stale) || polled;
        if due {
            self.processes_requested_at = Some(now);
        }
        due
    }

    /// Whether the sidebar should list the team sessions again now.
    pub(crate) fn team_due(&mut self, now: Instant) -> bool {
        let polled = (self.team_name.is_some() || self.show_team)
            && self
                .team_requested_at
                .is_none_or(|at| now.duration_since(at) >= TEAM_POLL);
        let due = std::mem::take(&mut self.team_stale) || polled;
        if due {
            self.team_requested_at = Some(now);
        }
        due
    }

    /// The read of a team session's conversation the open page needs now, if any: its first
    /// read, or another look at it now and then, which says only whether it moved when it did
    /// not.
    pub(crate) fn team_history_request(&mut self, now: Instant) -> Option<SessionSettingRequest> {
        let Some(AgentKey::Team(session)) = self.agent_view.clone() else {
            return None;
        };
        let read = self.team_histories.entry(session.clone()).or_default();
        let history = &mut read.history;
        if history
            .pending_since
            .is_some_and(|since| now.duration_since(since) < HISTORY_TIMEOUT)
        {
            return None;
        }
        let since_last = history.last_request.map(|at| now.duration_since(at));
        let due = if history.error.is_some() {
            since_last.is_none_or(|elapsed| elapsed >= HISTORY_RETRY)
        } else {
            !history.loaded || since_last.is_none_or(|elapsed| elapsed >= TEAM_HISTORY_POLL)
        };
        if !due {
            return None;
        }
        history.pending_since = Some(now);
        history.last_request = Some(now);
        Some(SessionSettingRequest::TeamHistory {
            session,
            known: history.loaded.then_some(history.revision),
        })
    }

    /// Take in what a team session did, or why it could not be read. A read that found the
    /// conversation where it was keeps the entries already held.
    pub(crate) fn apply_team_history(
        &mut self,
        session: String,
        result: Result<TeamSessionHistory, String>,
    ) {
        let read = self.team_histories.entry(session).or_default();
        read.history.pending_since = None;
        match result {
            Ok(team) => {
                read.history.error = None;
                read.history.loaded = true;
                read.messages = team.message_count;
                if !team.unchanged {
                    read.history.revision = team.revision;
                    read.history.entries = team.entries;
                    read.earlier = team.earlier;
                }
            }
            Err(error) => read.history.error = Some(error),
        }
    }

    /// The agent page's scroll for a frame of `total` document rows. A reader who scrolled up
    /// keeps the rows they read in place while the page grows under them, and an entry they
    /// opened or closed grows or shrinks in place; at the end of the page, the page follows it.
    pub(crate) fn agent_page_offset(&self, total: usize) -> usize {
        let offset = self.sidebar_preview_scroll_from_bottom;
        let layout = &self.agent_page.layout;
        if layout.view.is_none()
            || layout.view != self.agent_view
            || (offset == 0 && !self.agent_page.keep_top)
        {
            return offset;
        }
        (offset + total).saturating_sub(layout.total)
    }

    /// Adopt the agent page a frame painted: the scroll it settled on and where it put each
    /// entry. Returns whether the page has to be painted again, which a reveal of the focused
    /// entry asks for.
    pub(crate) fn adopt_agent_page_frame(&mut self, frame: Option<AgentPageFrame>) -> bool {
        let Some(frame) = frame else {
            self.agent_page.layout = AgentPageFrame::default();
            return false;
        };
        self.sidebar_preview_scroll_from_bottom = self
            .agent_page_offset(frame.total)
            .min(frame.total.saturating_sub(frame.rows));
        self.agent_page.keep_top = false;
        self.agent_page.layout = frame;
        if std::mem::take(&mut self.agent_page.reveal)
            && let Some(focus) = self.agent_page.focus.clone()
        {
            let before = self.sidebar_preview_scroll_from_bottom;
            self.reveal_page_entry(&focus);
            return self.sidebar_preview_scroll_from_bottom != before;
        }
        false
    }

    /// Scroll the page just enough to show `entry`, from where the last frame put it.
    fn reveal_page_entry(&mut self, entry: &PageEntry) {
        let layout = &self.agent_page.layout;
        let Some(&(_, start, end)) = layout
            .entries
            .iter()
            .find(|(candidate, ..)| candidate == entry)
        else {
            return;
        };
        let rows = layout.rows.max(1);
        let max = layout.total.saturating_sub(rows);
        let top = layout.window_top(self.sidebar_preview_scroll_from_bottom);
        let new_top = if start < top {
            start
        } else if end > top + rows {
            end.saturating_sub(rows).min(start)
        } else {
            return;
        };
        self.sidebar_preview_scroll_from_bottom = max.saturating_sub(new_top);
    }

    /// Move the focus to the next or the previous entry of the page. Without one, the first move
    /// lands on the first entry in view, or on the last one going back.
    fn move_page_focus(&mut self, forward: bool) {
        let layout = &self.agent_page.layout;
        if layout.entries.is_empty() {
            self.status = "Nothing to step through on this page yet".to_owned();
            return;
        }
        let last = layout.entries.len() - 1;
        let current = self
            .agent_page
            .focus
            .as_ref()
            .and_then(|focus| layout.entries.iter().position(|(entry, ..)| entry == focus));
        let next = match current {
            Some(index) if forward => (index + 1).min(last),
            Some(index) => index.saturating_sub(1),
            None => {
                let top = layout.window_top(self.sidebar_preview_scroll_from_bottom);
                let bottom = top + layout.rows.max(1);
                if forward {
                    layout
                        .entries
                        .iter()
                        .position(|(_, _, end)| *end > top)
                        .unwrap_or(last)
                } else {
                    layout
                        .entries
                        .iter()
                        .rposition(|(_, start, _)| *start < bottom)
                        .unwrap_or(0)
                }
            }
        };
        let entry = layout.entries[next].0.clone();
        self.reveal_page_entry(&entry);
        self.agent_page.focus = Some(entry);
    }

    /// Open the focused entry: unfold or fold what an agent did, or open the agent or the run it
    /// names. Without a focus, focus the first entry in view.
    fn activate_page_entry(&mut self) {
        let Some(entry) = self.agent_page.focus.clone() else {
            self.move_page_focus(true);
            return;
        };
        self.toggle_page_entry(entry);
    }

    /// What a press on `entry` does, from the keyboard or the mouse.
    pub(crate) fn toggle_page_entry(&mut self, entry: PageEntry) {
        match &entry {
            PageEntry::History(_) => {
                if !self.agent_page.toggled.remove(&entry) {
                    self.agent_page.toggled.insert(entry.clone());
                }
                self.agent_page.keep_top = true;
                self.agent_page.focus = Some(entry);
            }
            PageEntry::Agent(index) => {
                if let Some(task_id) = self
                    .agent_view
                    .as_ref()
                    .and_then(AgentKey::task_id)
                    .map(str::to_owned)
                {
                    self.open_agent(AgentKey::Step {
                        task_id,
                        index: *index,
                    });
                }
            }
            PageEntry::Run(task_id) => self.open_agent(AgentKey::Run(task_id.clone())),
        }
    }

    /// A press on screen row `row` of the agent page: it focuses the entry painted there and
    /// opens it. Returns whether the row held an entry.
    pub(crate) fn click_agent_page(&mut self, row: u16) -> bool {
        let layout = &self.agent_page.layout;
        let Some(offset) = row.checked_sub(layout.first_screen_row) else {
            return false;
        };
        if usize::from(offset) >= layout.rows {
            return false;
        }
        let document_row =
            layout.window_top(self.sidebar_preview_scroll_from_bottom) + usize::from(offset);
        let Some(entry) = layout
            .entries
            .iter()
            .find(|(_, start, end)| (*start..*end).contains(&document_row))
            .map(|(entry, ..)| entry.clone())
        else {
            return false;
        };
        self.toggle_page_entry(entry);
        true
    }

    /// Address the composer to the run `key` belongs to, or to the team session it names,
    /// steering it or queueing a follow-up.
    pub(crate) fn begin_subagent_steer(&mut self, key: &AgentKey, follow_up: bool) {
        let (target, label) = if let AgentKey::Team(id) = key {
            let Some(session) = self.team_session(id) else {
                self.status = "This team session is no longer registered".to_owned();
                return;
            };
            (SteerTarget::Team(id.clone()), team_session_label(session))
        } else {
            let Some(run) = key.task_id().and_then(|task_id| self.subagent_run(task_id)) else {
                self.status = "Select a subagent run to message it".to_owned();
                return;
            };
            if run.status != BackgroundSubagentStatus::Running {
                self.status = format!(
                    "The subagent run is {} and takes no messages",
                    crate::run_status_label(run.status)
                );
                return;
            }
            (SteerTarget::Run(run.task_id.clone()), run_title(run))
        };
        self.subagent_steer = Some(SubagentSteer {
            target,
            label: label.clone(),
            follow_up,
        });
        // The composer takes the keys; the page stays in view while the reader types.
        self.sidebar_focused = false;
        self.status = if follow_up {
            format!("Follow up {label} · Enter queue · Esc cancel")
        } else {
            format!("Steer {label} · Enter send · Esc cancel")
        };
    }

    /// Stop the run, workflow, or background process `key` belongs to on the second press of the
    /// stop key within [`STOP_CONFIRM_WINDOW`]; the first press says what a second one does.
    pub(crate) fn request_subagent_stop(&mut self, key: &AgentKey) -> Option<Action> {
        let confirm = |app: &mut App, armed_key: String, label: &str| -> bool {
            let now = Instant::now();
            let confirmed = app.stop_armed.as_ref().is_some_and(|(armed, at)| {
                armed == &armed_key && now.duration_since(*at) <= STOP_CONFIRM_WINDOW
            });
            if confirmed {
                app.stop_armed = None;
                app.status = format!("Stopping {label}…");
                true
            } else {
                app.stop_armed = Some((armed_key, now));
                app.status = format!("Press x again to stop {label}");
                false
            }
        };

        match key {
            AgentKey::Workflow(run_id) => {
                let Some(workflow) = self.workflow_runs.iter().find(|run| &run.id == run_id) else {
                    self.status = "This workflow run is no longer listed".to_owned();
                    return None;
                };
                if !workflow.is_active() {
                    let state = if workflow.cancelled {
                        "cancelled"
                    } else if workflow.failed {
                        "failed"
                    } else {
                        "finished"
                    };
                    self.status = format!("The workflow is already {state}");
                    return None;
                }
                let label = workflow_title(self, workflow);
                let run_id = run_id.clone();
                if !confirm(self, format!("wf:{run_id}"), &label) {
                    return None;
                }
                self.workflows_stale = true;
                Some(Action::Subagent(SessionSettingRequest::StopWorkflow {
                    run_id,
                }))
            }
            AgentKey::Process(session_id) => {
                let Some(process) = self.background_process(session_id) else {
                    self.status = "This background process is no longer listed".to_owned();
                    return None;
                };
                if !process.is_running() {
                    self.status = "The background process has already exited".to_owned();
                    return None;
                }
                let label = process_title(process);
                let session_id = session_id.clone();
                if !confirm(self, format!("proc:{session_id}"), &label) {
                    return None;
                }
                self.processes_stale = true;
                Some(Action::Subagent(SessionSettingRequest::StopProcess {
                    session_id,
                }))
            }
            AgentKey::Team(_) => {
                self.status = "A team session runs on its own: message it with s or f".to_owned();
                None
            }
            AgentKey::Run(_) | AgentKey::Step { .. } => {
                let Some(run) = key.task_id().and_then(|task_id| self.subagent_run(task_id)) else {
                    self.status = "Select a subagent run to stop it".to_owned();
                    return None;
                };
                if !run_is_active(run.status) {
                    self.status = format!(
                        "The subagent run is already {}",
                        crate::run_status_label(run.status)
                    );
                    return None;
                }
                let task_id = run.task_id.clone();
                let label = run_title(run);
                if !confirm(self, task_id.clone(), &label) {
                    return None;
                }
                Some(Action::Subagent(SessionSettingRequest::StopSubagent {
                    task_id,
                }))
            }
        }
    }

    /// A second click opens the entry. When already reading an agent, one click opens another.
    pub(crate) fn click_agent(&mut self, key: AgentKey) -> Option<Action> {
        let now = Instant::now();
        let double = self.sidebar_last_click.as_ref().is_some_and(|(last, at)| {
            last == &key && now.duration_since(*at) <= DOUBLE_CLICK_WINDOW
        });
        self.sidebar_last_click = (!double).then(|| (key.clone(), now));
        let action = if self.sidebar_focused {
            None
        } else {
            self.focus_agents()
        };
        if double || self.agent_view.is_some() {
            self.open_agent(key);
        } else {
            self.select_agent(key);
        }
        action
    }

    /// The keys while the sidebar or the agent page has them. Every key is taken, so nothing
    /// reaches the composer behind them.
    pub(crate) fn handle_agents_key(&mut self, key: KeyEvent) -> Action {
        if self.agent_view.is_some() {
            return self.handle_agent_page_key(key);
        }
        let selected = self.selected_agent();
        match key.code {
            KeyCode::Esc => {
                self.blur_agents();
                self.status = "Sidebar unfocused · Ctrl+B to return".to_owned();
            }
            KeyCode::Up | KeyCode::Char('k') => self.move_agent_selection(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_agent_selection(1),
            KeyCode::PageUp => self.move_agent_selection(-5),
            KeyCode::PageDown => self.move_agent_selection(5),
            KeyCode::Home | KeyCode::Char('g') => self.move_agent_selection(isize::MIN / 2),
            KeyCode::End | KeyCode::Char('G') => self.move_agent_selection(isize::MAX / 2),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                if let Some(key) = selected {
                    self.open_agent(key);
                }
            }
            // Space shows or hides the agent's conversation in place; Enter opens its page.
            KeyCode::Char(' ') => {
                if let Some(key) = selected {
                    self.toggle_sidebar_preview(&key);
                }
            }
            KeyCode::Char('s') => {
                if let Some(key) = selected {
                    self.begin_subagent_steer(&key, false);
                }
            }
            KeyCode::Char('f') => {
                if let Some(key) = selected {
                    self.begin_subagent_steer(&key, true);
                }
            }
            KeyCode::Char('x') => {
                if let Some(key) = selected {
                    return self.request_subagent_stop(&key).unwrap_or(Action::None);
                }
            }
            // The list reads the workflows and the team again; the process snapshot is refreshed
            // too, for the process page.
            KeyCode::Char('r') => {
                self.status = "Refreshing workflows, processes, and the team…".to_owned();
                self.processes_stale = true;
                self.team_stale = true;
                return Action::Subagent(SessionSettingRequest::Workflows);
            }
            _ => {}
        }
        Action::None
    }

    fn handle_agent_page_key(&mut self, key: KeyEvent) -> Action {
        let Some(view) = self.agent_view.clone() else {
            return Action::None;
        };
        let scroll = |app: &mut App, rows: isize| {
            app.sidebar_preview_scroll_from_bottom = if rows >= 0 {
                app.sidebar_preview_scroll_from_bottom
                    .saturating_add(rows as usize)
            } else {
                app.sidebar_preview_scroll_from_bottom
                    .saturating_sub(rows.unsigned_abs())
            };
        };
        let page = self.agent_page.layout.rows.saturating_sub(2).max(1) as isize;
        match key.code {
            // Esc lets go of the focused entry first, then goes up a page.
            KeyCode::Esc if self.agent_page.focus.is_some() => {
                self.agent_page.focus = None;
                self.status = page_status(self);
            }
            KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') => self.leave_agent_page(&view),
            KeyCode::Up | KeyCode::Char('k') => scroll(self, 1),
            KeyCode::Down | KeyCode::Char('j') => scroll(self, -1),
            KeyCode::PageUp => scroll(self, page),
            KeyCode::PageDown => scroll(self, -page),
            KeyCode::Home | KeyCode::Char('g') => scroll(self, isize::MAX / 2),
            KeyCode::End | KeyCode::Char('G') => self.sidebar_preview_scroll_from_bottom = 0,
            KeyCode::Tab | KeyCode::Char('n') => self.move_page_focus(true),
            KeyCode::BackTab | KeyCode::Char('p') => self.move_page_focus(false),
            KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Right | KeyCode::Char('l') => {
                self.activate_page_entry();
            }
            KeyCode::Char('e') => {
                self.agent_page.expand_all = !self.agent_page.expand_all;
                self.agent_page.toggled.clear();
                self.agent_page.keep_top = true;
                self.status = if self.agent_page.expand_all {
                    "Every entry open · e to fold them".to_owned()
                } else {
                    "Entries folded · e to open them all".to_owned()
                };
            }
            KeyCode::Char('[') => self.move_agent_selection(-1),
            KeyCode::Char(']') => self.move_agent_selection(1),
            KeyCode::Char('s') => self.begin_subagent_steer(&view, false),
            KeyCode::Char('f') => self.begin_subagent_steer(&view, true),
            KeyCode::Char('x') => {
                return self.request_subagent_stop(&view).unwrap_or(Action::None);
            }
            KeyCode::Char('r') if matches!(view, AgentKey::Workflow(_)) => {
                self.status = "Refreshing workflows…".to_owned();
                return Action::Subagent(SessionSettingRequest::Workflows);
            }
            KeyCode::Char('r') if matches!(view, AgentKey::Process(_)) => {
                self.status = "Refreshing background processes…".to_owned();
                return Action::Subagent(SessionSettingRequest::Processes);
            }
            // A team session's page reads its conversation again at once.
            KeyCode::Char('r') if matches!(view, AgentKey::Team(_)) => {
                if let AgentKey::Team(id) = &view
                    && let Some(read) = self.team_histories.get_mut(id)
                {
                    read.history.last_request = None;
                    read.history.error = None;
                }
                self.team_stale = true;
                self.status = "Reading the team session again…".to_owned();
            }
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.blur_agents();
            }
            _ => {}
        }
        Action::None
    }
}

/// The keys `key` takes, in the order the footer gives them room: opening it, what it lets the
/// reader do to it, and leaving. Only what the entry answers is offered: a finished run takes no
/// message and stops no more, a team session is messaged but never stopped from here, and a
/// workflow is read again with `r`.
pub(crate) fn entry_hints(app: &App, key: Option<&AgentKey>, on_page: bool) -> Vec<&'static str> {
    let mut hints = if on_page {
        vec!["esc back", "n/p step", "⏎ open"]
    } else if key.is_some_and(|key| app.preview_agent(key).is_some()) {
        vec!["⏎ open", "space preview"]
    } else {
        vec!["⏎ open"]
    };
    match key {
        Some(key @ (AgentKey::Run(_) | AgentKey::Step { .. })) => {
            if key
                .task_id()
                .and_then(|task_id| app.subagent_run(task_id))
                .is_some_and(|run| run.status == BackgroundSubagentStatus::Running)
            {
                hints.extend(["s steer", "x stop", "f follow up"]);
            }
        }
        Some(AgentKey::Team(_)) => hints.extend(["s steer", "f follow up", "r reload"]),
        Some(AgentKey::Workflow(id)) => {
            if app
                .workflow_runs
                .iter()
                .any(|run| &run.id == id && run.is_active())
            {
                hints.push("x stop");
            }
            hints.push("r refresh");
        }
        Some(AgentKey::Process(id)) => {
            if app
                .background_process(id)
                .is_some_and(BackgroundProcessSnapshot::is_running)
            {
                hints.push("x stop");
            }
            hints.push("r refresh");
        }
        None => hints.clear(),
    }
    if on_page {
        hints.push("[ ] agents");
    } else {
        hints.insert(0, "↑↓ select");
        hints.push("esc");
    }
    hints
}

/// The status line while the agent page has the keys.
fn page_status(app: &App) -> String {
    let mut status = "Agent · ".to_owned();
    status.push_str(&entry_hints(app, app.agent_view.as_ref(), true).join(" · "));
    status.push_str(" · e open all");
    status
}

/// The status line while the sidebar has the keys.
fn agents_status(app: &App) -> String {
    let empty = sidebar_menu(app).is_empty() && app.team_sessions.is_empty();
    if empty && app.team_name.is_none() {
        "Agents · none yet · /team join works with other sessions · Esc back".to_owned()
    } else if empty {
        "Agents · nothing running · Esc back".to_owned()
    } else {
        format!(
            "Agents · {}",
            entry_hints(app, app.selected_agent().as_ref(), false).join(" · ")
        )
    }
}
