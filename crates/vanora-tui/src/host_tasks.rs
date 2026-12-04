//! Discover capacity, approve submissions, and follow Host tasks from the source tab.

use std::{future::Future, io::Write as _, time::SystemTime};

use anyhow::ensure;
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;
use vanora_client::RemoteServerHttpError;
use vanora_core::{host_capacity, host_task_files};
use vanora_protocol::{
    InteractionRequestMessage,
    host_capacity::HostCapacity,
    host_task::{
        HostTaskFileChange, HostTaskObservation, HostTaskRecord, HostTaskRequest, HostTaskStatus,
        HostTaskVersion, HostTaskVersionSource,
    },
};

use super::*;

type EventTx = mpsc::UnboundedSender<(usize, UiEvent)>;

#[derive(Default)]
pub(crate) struct TaskUi {
    pub(crate) managed_task_id: Option<String>,
    panel: Option<Panel>,
    records: BTreeMap<(String, String), TaskRow>,
    monitors: HashMap<(String, String), JoinHandle<()>>,
    waiting: BTreeMap<(String, String), Vec<InteractionRequestMessage>>,
    announced: HashSet<(String, String)>,
    delivering: HashSet<(String, String)>,
    delivered: HashSet<(String, String)>,
    proposal: Option<ProposalId>,
    approved_proposal: Option<ProposalId>,
    resumed: bool,
    request_id: u64,
}

impl Drop for TaskUi {
    fn drop(&mut self) {
        for task in self.monitors.values() {
            task.abort();
        }
    }
}

impl TaskUi {
    pub(crate) fn is_open(&self) -> bool {
        self.panel.is_some()
    }

    pub(crate) fn awaiting_reply_on(&self) -> Option<&str> {
        self.waiting
            .first_key_value()
            .map(|((host, _), _)| host.as_str())
    }

    fn next_request(&mut self) -> u64 {
        self.request_id = self.request_id.wrapping_add(1);
        self.request_id
    }

    pub(crate) fn withdraw_proposal(&mut self, id: ProposalId) {
        if self.proposal == Some(id) {
            self.proposal = None;
            self.next_request();
            self.panel = None;
        }
    }

    pub(crate) fn finish_proposal(&mut self) {
        if let Some(id) = self.proposal {
            self.withdraw_proposal(id);
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum ProposalId {
    Local(u64),
    Remote(u64),
}

enum Panel {
    Loading(&'static str),
    Targets {
        draft: Draft,
        targets: Vec<Target>,
        selected: usize,
    },
    Directory(Draft),
    Version {
        draft: Draft,
        selected: usize,
    },
    Confirm {
        approval: Box<Approval>,
        trust: bool,
        first_row: usize,
    },
    List {
        selected: usize,
    },
    Detail {
        key: (String, String),
        first_row: usize,
    },
    Download {
        key: (String, String),
        directory: String,
    },
    Capacity {
        hosts: Vec<CandidateCapacity>,
        first_row: usize,
    },
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
struct Target {
    host: String,
    workspace: String,
    purpose: Option<String>,
}

#[derive(Clone)]
enum Source {
    Local(PathBuf),
    Remote {
        client: RemoteServerClient,
        session: String,
        workspace: Option<String>,
    },
}

enum RetainOrigin {
    Local(SessionReadHandle),
    Remote(RemoteServerClient, String),
}

impl RetainOrigin {
    fn from_tab(tab: &Tab, hosts: &hosts::Hosts) -> Result<Self> {
        match hosts.mode(tab) {
            SessionMode::Local(_) => Ok(Self::Local(
                tab.session_reader
                    .clone()
                    .context("local session is unavailable")?,
            )),
            SessionMode::Remote(remote) => Ok(Self::Remote(
                remote.client.clone(),
                tab.remote_session_id
                    .clone()
                    .context("remote session is unavailable")?,
            )),
        }
    }

    async fn retain(&self) -> Result<()> {
        match self {
            Self::Local(reader) => {
                let reader = reader.clone();
                tokio::task::spawn_blocking(move || reader.persist_draft()).await?
            }
            Self::Remote(client, id) => client.retain_host_task_origin(id).await,
        }
    }
}

impl Source {
    async fn version(self) -> Result<HostTaskVersion> {
        match self {
            Self::Local(directory) => {
                tokio::task::spawn_blocking(move || host_task_files::inspect(&directory)).await?
            }
            Self::Remote {
                client, session, ..
            } => client.host_task_source_version(&session).await,
        }
    }

    async fn capacity(self) -> Result<HostCapacity> {
        match self {
            Self::Local(directory) => Ok(host_capacity::sample(&directory).await),
            Self::Remote {
                client, workspace, ..
            } => client.host_capacity(workspace.as_deref()).await,
        }
    }
}

struct Origin {
    host: String,
    session: String,
    source: Source,
}

pub(crate) struct Draft {
    id: String,
    origin: Origin,
    target: Option<Target>,
    task: String,
    reason: Option<String>,
    working_directory: String,
    requester: Option<UiInteractionRequest>,
}

struct Approval {
    id: String,
    target: Target,
    request: HostTaskRequest,
    version_source: HostTaskVersionSource,
    reason: Option<String>,
    requester: Option<UiInteractionRequest>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Receipt {
    id: String,
    target_host: String,
    request: HostTaskRequest,
    #[serde(default)]
    version_source: Option<HostTaskVersionSource>,
    #[serde(default)]
    reason: Option<String>,
    /// Model-initiated tasks can notify their source after submission.
    model_requested: bool,
    #[serde(skip)]
    delivered: bool,
}

impl Receipt {
    fn matches_proposal(
        &self,
        draft: &Draft,
        host: &str,
        workspace: &str,
        version: &HostTaskVersionSource,
    ) -> bool {
        self.target_host == host
            && self.request.source_session_id == draft.origin.session
            && self.request.source_host == draft.origin.host
            && self.request.workspace == workspace
            && self.request.working_directory == draft.working_directory
            && self.request.task == draft.task
            && self.version_source.as_ref() == Some(version)
            && self.request.version.is_some()
            && self.reason == draft.reason
            && self.model_requested
    }
}

#[derive(Clone)]
pub(crate) struct TaskRow {
    host: String,
    record: Option<HostTaskRecord>,
    receipt: Option<Receipt>,
    error: Option<String>,
}

impl TaskRow {
    fn diagnostics(&self) -> impl Iterator<Item = &str> {
        self.record
            .as_ref()
            .and_then(|record| record.error.as_deref())
            .into_iter()
            .chain(self.error.as_deref())
    }
    fn id(&self) -> &str {
        self.record
            .as_ref()
            .map(|record| record.id.as_str())
            .or_else(|| self.receipt.as_ref().map(|receipt| receipt.id.as_str()))
            .expect("a Host task row has a Core record or local receipt")
    }

    fn key(&self) -> (String, String) {
        (self.host.clone(), self.id().to_owned())
    }

    fn request(&self) -> &HostTaskRequest {
        self.record
            .as_ref()
            .map(|record| &record.request)
            .or_else(|| self.receipt.as_ref().map(|receipt| &receipt.request))
            .expect("a Host task row has a request")
    }

    fn status(&self) -> &'static str {
        self.record
            .as_ref()
            .map_or("submission unconfirmed", |record| record.status.as_str())
    }

    fn can_retry(&self) -> bool {
        self.record.is_none()
            && self
                .receipt
                .as_ref()
                .is_some_and(|receipt| receipt.request.version.is_some())
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CandidateCapacity {
    #[serde(flatten)]
    target: Target,
    available: bool,
    capacity: Option<HostCapacity>,
    error: Option<String>,
}

pub(crate) enum TaskAction {
    Command(String),
    Target(usize),
    ChooseVersion,
    InspectVersion(HostTaskVersionSource),
    Confirm(bool),
    Dismiss,
    Show(usize),
    Details,
    Open,
    Cancel,
    Retry,
    Download,
    Forward,
    Save(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Observation {
    Progress,
    Missing,
    RecoveredCompletion,
    LiveCompletion,
}

pub(crate) enum Event {
    VersionInspected {
        generation: u64,
        result: Result<HostTaskVersion>,
        draft: Box<Draft>,
        version_source: HostTaskVersionSource,
    },
    Submitted {
        generation: Option<u64>,
        row: Box<TaskRow>,
        requester: Option<UiInteractionRequest>,
    },
    Records {
        generation: Option<u64>,
        rows: Vec<TaskRow>,
    },
    Updated {
        row: Box<TaskRow>,
        observation: Observation,
        interactions: Option<Vec<InteractionRequestMessage>>,
    },
    Capacity {
        generation: Option<u64>,
        requester: Option<UiInteractionRequest>,
        source: Option<Box<CandidateCapacity>>,
        hosts: Vec<CandidateCapacity>,
    },
    Status {
        requester: UiInteractionRequest,
        result: Result<serde_json::Value>,
    },
    Delivered {
        key: (String, String),
        result: Result<bool>,
    },
    Notice(Result<String>),
}

fn origin(tab: &Tab, hosts: &hosts::Hosts) -> Result<Origin> {
    let session = tab
        .branch_source_id()
        .context("source session is unavailable")?
        .to_string();
    match hosts.mode(tab) {
        SessionMode::Local(_) => {
            let local = tab
                .local_resources
                .as_ref()
                .context("local workspace is unavailable")?;
            Ok(Origin {
                host: "local".to_owned(),
                session,
                source: Source::Local(local.directory.clone()),
            })
        }
        SessionMode::Remote(remote) => {
            ensure!(
                remote.access.session_id().is_none(),
                "Host tasks require access to the source Core"
            );
            Ok(Origin {
                host: tab.host.as_deref().unwrap_or("connected-core").to_owned(),
                source: Source::Remote {
                    client: remote.client.clone(),
                    session: session.clone(),
                    workspace: tab.remote_workspace.as_deref().map(str::to_owned),
                },
                session,
            })
        }
    }
}

fn selected_targets(origin_tab: &Tab, tabs: &[Tab], hosts: &hosts::Hosts) -> Vec<Target> {
    tabs.iter().filter_map(|tab| {
        let host = tab.host.as_deref()?;
        let workspace = tab.remote_workspace.as_deref()?;
        if origin_tab.host.as_deref() == Some(host)
            || tab.app.is_view_only()
            || !matches!(hosts.mode(tab), SessionMode::Remote(remote) if remote.access.session_id().is_none())
            || workspace.split(['/', '\\']).collect::<Vec<_>>().windows(2)
                .any(|pair| pair == [".vanora", "host-tasks"])
        {
            return None;
        }
        Some(Target {
            host: host.to_owned(),
            workspace: workspace.to_owned(),
            purpose: hosts.purpose(host).map(str::to_owned),
        })
    }).collect::<std::collections::BTreeSet<_>>().into_iter().collect()
}

fn source_target(origin: &Origin) -> Target {
    let workspace = match &origin.source {
        Source::Local(directory) => directory.display().to_string(),
        Source::Remote { workspace, .. } => workspace.clone().unwrap_or_default(),
    };
    Target {
        host: origin.host.clone(),
        workspace,
        purpose: None,
    }
}

fn event(tx: EventTx, id: usize, job: impl Future<Output = Event> + Send + 'static) {
    tokio::spawn(async move {
        let next = job.await;
        let _ = tx.send((id, UiEvent::HostTask(Box::new(next))));
    });
}

pub(crate) fn cancel_managed_task(tab: &mut Tab, mode: &SessionMode, event_tx: &EventTx) -> bool {
    let (Some(id), SessionMode::Remote(remote)) =
        (tab.app.host_tasks.managed_task_id.clone(), mode)
    else {
        return false;
    };
    let client = remote.client.clone();
    // The destination worker withdraws the prompt when cancellation takes effect.
    tab.app
        .set_flash("Cancelling Host task…".to_owned(), Duration::from_secs(4));
    event(event_tx.clone(), tab.id, async move {
        Event::Notice(
            client
                .cancel_host_task(&id)
                .await
                .map(|record| format!("Host task · {}", record.status.as_str()))
                .context("Could not cancel Host task"),
        )
    });
    true
}

fn list_hosts(
    tab: &Tab,
    hosts: &hosts::Hosts,
    selected: &[Target],
) -> Vec<(Target, Result<RemoteServerClient>)> {
    let open: std::collections::BTreeSet<_> =
        selected.iter().map(|target| target.host.as_str()).collect();
    let unopened = hosts
        .autocomplete
        .iter()
        .filter(|item| item.value != "local" && Some(item.value.as_str()) != tab.host.as_deref())
        .filter(|item| !open.contains(item.value.as_str()))
        .map(|item| Target {
            host: item.value.clone(),
            workspace: String::new(),
            purpose: hosts.purpose(&item.value).map(str::to_owned),
        });
    selected
        .iter()
        .cloned()
        .chain(unopened)
        .map(|target| {
            let client = hosts.client_for(&target.host);
            (target, client)
        })
        .collect()
}

fn read_capacity(
    tab: &mut Tab,
    origin: Origin,
    candidates: Vec<(Target, Result<RemoteServerClient>)>,
    requester: Option<UiInteractionRequest>,
    event_tx: &EventTx,
) {
    let generation = requester.is_none().then(|| {
        tab.app.host_tasks.panel = Some(Panel::Loading("Reading Host capacity…"));
        tab.app.host_tasks.next_request()
    });
    event(event_tx.clone(), tab.id, async move {
        let source_target = source_target(&origin);
        let source = tokio::spawn(async move {
            let result = origin.source.capacity().await;
            candidate_capacity(source_target, result)
        });
        let mut queries = tokio::task::JoinSet::new();
        for (target, client) in candidates {
            queries.spawn(async move {
                let result = match client {
                    Ok(client) => {
                        client
                            .host_capacity(
                                (!target.workspace.is_empty()).then_some(target.workspace.as_str()),
                            )
                            .await
                    }
                    Err(error) => Err(error),
                };
                candidate_capacity(target, result)
            });
        }
        let mut hosts = Vec::new();
        while let Some(result) = queries.join_next().await {
            if let Ok(candidate) = result {
                hosts.push(candidate);
            }
        }
        hosts.sort_by(|left, right| left.target.cmp(&right.target));
        Event::Capacity {
            generation,
            requester,
            source: source.await.ok().map(Box::new),
            hosts,
        }
    });
}

fn candidate_capacity(target: Target, result: Result<HostCapacity>) -> CandidateCapacity {
    let (capacity, error) = match result {
        Ok(capacity) => (Some(capacity), None),
        Err(error) => (None, Some(format!("{error:#}"))),
    };
    CandidateCapacity {
        target,
        available: capacity.is_some(),
        capacity,
        error,
    }
}

fn prepare_version(
    tab: &mut Tab,
    hosts: &hosts::Hosts,
    draft: Draft,
    version_source: HostTaskVersionSource,
    event_tx: &EventTx,
) {
    tab.app.host_tasks.panel = Some(Panel::Loading("Checking code version…"));
    let generation = tab.app.host_tasks.next_request();
    let client = destination_client(hosts, &draft);
    event(event_tx.clone(), tab.id, async move {
        let result = inspect_version(&draft, client, &version_source).await;
        Event::VersionInspected {
            generation,
            result,
            draft: Box::new(draft),
            version_source,
        }
    });
}

fn destination_client(hosts: &hosts::Hosts, draft: &Draft) -> Result<RemoteServerClient> {
    let target = draft
        .target
        .as_ref()
        .context("select a target Host workspace")?;
    hosts.client_for(&target.host)
}

async fn inspect_version(
    draft: &Draft,
    client: Result<RemoteServerClient>,
    version_source: &HostTaskVersionSource,
) -> Result<HostTaskVersion> {
    let target = draft
        .target
        .as_ref()
        .context("select a target Host workspace")?;
    match version_source {
        HostTaskVersionSource::SourceWorkspace => draft.origin.source.clone().version().await,
        HostTaskVersionSource::DestinationWorkspace => {
            client?
                .host_task_destination_version(&target.workspace)
                .await
        }
        HostTaskVersionSource::Expected { version } => Ok(version.clone()),
    }
}

pub(crate) fn coordinate(
    tab_id: usize,
    requester: UiInteractionRequest,
    tabs: &mut [Tab],
    hosts: &hosts::Hosts,
    event_tx: &EventTx,
) {
    use vanora_protocol::host_task::HostCoordinationRequest;
    let Some(index) = tabs.iter().position(|tab| tab.id == tab_id) else {
        return;
    };
    let InteractionKind::HostCoordination { request } = requester.kind() else {
        return;
    };
    let request = request.clone();
    let tab = &tabs[index];
    let targets = selected_targets(tab, tabs, hosts);
    let source = origin(tab, hosts);
    let tab_data = match source {
        Ok(source) => source,
        Err(error) => return reply(tab, requester, Err(error)),
    };
    match request {
        HostCoordinationRequest::Discover => {
            let candidates = list_hosts(tab, hosts, &targets);
            read_capacity(
                &mut tabs[index],
                tab_data,
                candidates,
                Some(requester),
                event_tx,
            );
        }
        HostCoordinationRequest::Inspect { host, workspace } => {
            let client = targets
                .iter()
                .find(|target| target.host == host && target.workspace == workspace)
                .context("open the target Host workspace in a Vanora tab before inspecting it")
                .and_then(|target| hosts.client_for(&target.host));
            event(event_tx.clone(), tab_id, async move {
                let result = async {
                    let client = client?;
                    let (source, destination) = tokio::join!(
                        tab_data.source.version(),
                        client.host_task_destination_version(&workspace),
                    );
                    let inspection = |result: Result<HostTaskVersion>| match result {
                        Ok(version) => (Some(version), None),
                        Err(error) => (None, Some(format!("{error:#}"))),
                    };
                    let (source_version, source_error) = inspection(source);
                    let (destination_version, destination_error) = inspection(destination);
                    Ok(serde_json::json!({
                        "host": host,
                        "workspace": workspace,
                        "sourceVersion": source_version,
                        "sourceError": source_error,
                        "destinationVersion": destination_version,
                        "destinationError": destination_error,
                    }))
                }
                .await;
                Event::Status { requester, result }
            });
        }
        HostCoordinationRequest::Delegate {
            host,
            workspace,
            task,
            reason,
            working_directory,
            version,
        } => {
            let proposal = proposal_id(&requester);
            if tabs[index].app.host_tasks.proposal == Some(proposal)
                || tabs[index].app.host_tasks.approved_proposal == Some(proposal)
            {
                // A reconnected event stream can replay a pending proposal.
                return;
            }
            let busy = tabs[index].app.host_tasks.is_open();
            if busy && matches!(proposal, ProposalId::Local(_)) {
                return reply(
                    &tabs[index],
                    requester,
                    Err(anyhow::anyhow!("a Host task panel is already open")),
                );
            }
            let target = targets
                .into_iter()
                .find(|target| target.host == host && target.workspace == workspace);
            if target.is_none() && matches!(proposal, ProposalId::Local(_)) {
                return reply(
                    &tabs[index],
                    requester,
                    Err(anyhow::anyhow!(
                        "open the target Host workspace in a Vanora tab before proposing a task"
                    )),
                );
            }
            let id = match proposal {
                ProposalId::Local(_) => uuid::Uuid::new_v4().to_string(),
                ProposalId::Remote(id) => replay_task_id(&tab_data.session, id),
            };
            let draft = Draft {
                id,
                origin: tab_data,
                target,
                task,
                reason: Some(reason),
                working_directory,
                requester: Some(requester),
            };
            if !busy {
                tabs[index].app.host_tasks.proposal = Some(proposal);
            }
            if matches!(proposal, ProposalId::Remote(_)) {
                resume_or_prepare(
                    &mut tabs[index],
                    hosts,
                    draft,
                    host,
                    workspace,
                    *version,
                    event_tx,
                );
            } else {
                prepare_version(&mut tabs[index], hosts, draft, *version, event_tx);
            }
        }
        HostCoordinationRequest::Status { host, id } => {
            let client = hosts.client_for(&host);
            event(event_tx.clone(), tab_id, async move {
                let result = async {
                    let record = client?.host_task(&id).await?;
                    ensure!(
                        record.request.source_session_id == tab_data.session,
                        "Host task belongs to a different originating session"
                    );
                    Ok(serde_json::json!({
                        "id": record.id,
                        "host": host,
                        "workspace": record.workspace,
                        "workingDirectory": record.working_directory,
                        "expectedVersion": record.request.version,
                        "observedVersion": record.observed_version,
                        "status": record.status,
                        "result": record.result,
                        "error": record.error,
                        "changesAvailable": record.changes_available,
                    }))
                }
                .await;
                Event::Status { requester, result }
            });
        }
    }
}

fn replay_task_id(session: &str, interaction: u64) -> String {
    // Core reseeds the remote ID sequence on worker restarts. Across stream
    // and frontend restarts a pending interaction keeps its original ID.
    let key = format!("vanora/host-task/remote-interaction/v1/{session}/{interaction}");
    let hash = host_task_files::digest(key.as_bytes());
    uuid::Uuid::parse_str(&hash[..32])
        .expect("SHA-256 provides a 16-byte task identity")
        .to_string()
}

fn resume_or_prepare(
    tab: &mut Tab,
    hosts: &hosts::Hosts,
    mut draft: Draft,
    host: String,
    workspace: String,
    version_source: HostTaskVersionSource,
    event_tx: &EventTx,
) {
    let generation = (!tab.app.host_tasks.is_open()).then(|| {
        tab.app.host_tasks.panel = Some(Panel::Loading("Checking approval for Host task…"));
        tab.app.host_tasks.next_request()
    });
    let client = hosts.client_for(&host);
    let retain = RetainOrigin::from_tab(tab, hosts);
    event(event_tx.clone(), tab.id, async move {
        let source_id = draft.origin.session.clone();
        let task_id = draft.id.clone();
        let recovered = async {
            let directory = receipt_directory(&source_id, &task_id)?;
            tokio::task::spawn_blocking(move || read_receipt(&directory, &source_id, &task_id))
                .await?
        }
        .await;
        let result = match recovered {
            Ok(Some(receipt))
                if receipt.matches_proposal(&draft, &host, &workspace, &version_source) =>
            {
                let row = submit(receipt, client, retain).await;
                return Event::Submitted {
                    generation,
                    row: Box::new(row),
                    requester: draft.requester.take(),
                };
            }
            Ok(Some(_)) => Err(anyhow::anyhow!(
                "this remote proposal conflicts with an approved task"
            )),
            Ok(None) if generation.is_none() => {
                Err(anyhow::anyhow!("a Host task panel is already open"))
            }
            Ok(None) if draft.target.is_some() => {
                inspect_version(&draft, client, &version_source).await
            }
            Ok(None) => Err(anyhow::anyhow!(
                "open the target Host workspace in a Vanora tab before proposing a task"
            )),
            Err(error) => Err(error),
        };
        match generation {
            Some(generation) => Event::VersionInspected {
                generation,
                draft: Box::new(draft),
                result,
                version_source,
            },
            None => Event::Status {
                requester: draft
                    .requester
                    .take()
                    .expect("a remote delegation has a requester"),
                result: result.map(|_| serde_json::Value::Null),
            },
        }
    });
}

fn proposal_id(requester: &UiInteractionRequest) -> ProposalId {
    requester
        .local_id()
        .map(ProposalId::Local)
        .or_else(|| requester.remote_id().map(ProposalId::Remote))
        .expect("each interaction has a local or remote ID")
}

fn reply(tab: &Tab, requester: UiInteractionRequest, result: Result<serde_json::Value>) {
    use vanora_protocol::host_task::HostCoordinationResponse;
    let (value, error) = match result {
        Ok(value) => (Some(value), None),
        Err(error) => (None, Some(format!("{error:#}"))),
    };
    let response = InteractionResponse::HostCoordination(HostCoordinationResponse { value, error });
    if let Ok(Some(remote)) = requester.respond(response)
        && let Some(sender) = &tab.remote_interaction_tx
    {
        let _ = sender.send(remote);
    }
}

pub(crate) fn perform(
    action: TaskAction,
    tabs: &mut [Tab],
    active: &mut usize,
    next_tab_id: &mut usize,
    hosts: &mut hosts::Hosts,
    event_tx: &EventTx,
) {
    if let TaskAction::Command(arguments) = action {
        let tab = &tabs[*active];
        let request = (|| {
            let source = origin(tab, hosts)?;
            let targets = selected_targets(tab, tabs, hosts);
            Ok::<_, anyhow::Error>((source, targets))
        })();
        let tab = &mut tabs[*active];
        match request {
            Ok((origin, targets)) => command(tab, hosts, origin, targets, &arguments, event_tx),
            Err(error) => report(&mut tab.app, &format!("{error:#}")),
        }
        return;
    }
    let tab = &mut tabs[*active];
    match action {
        TaskAction::Dismiss => dismiss(tab),
        TaskAction::Target(index) => {
            let Some(Panel::Targets {
                mut draft, targets, ..
            }) = tab.app.host_tasks.panel.take()
            else {
                return;
            };
            draft.target = targets.get(index).cloned();
            tab.app.host_tasks.panel = Some(Panel::Directory(draft));
        }
        TaskAction::ChooseVersion => {
            let Some(Panel::Directory(draft)) = tab.app.host_tasks.panel.take() else {
                return;
            };
            tab.app.host_tasks.panel = Some(Panel::Version { draft, selected: 0 });
        }
        TaskAction::InspectVersion(version) => {
            let Some(Panel::Version { draft, .. }) = tab.app.host_tasks.panel.take() else {
                return;
            };
            prepare_version(tab, hosts, draft, version, event_tx);
        }
        TaskAction::Confirm(trust_workspace) => {
            let Some(Panel::Confirm { approval, .. }) = tab.app.host_tasks.panel.take() else {
                return;
            };
            confirm(tab, hosts, *approval, trust_workspace, event_tx);
        }
        TaskAction::Show(index) => {
            if let Some(row) = tab.app.host_tasks.records.values().nth(index) {
                tab.app.host_tasks.panel = Some(Panel::Detail {
                    key: row.key(),
                    first_row: 0,
                });
            }
        }
        TaskAction::Details => tab.app.host_tasks.panel = Some(Panel::List { selected: 0 }),
        TaskAction::Open => {
            let Some(row) = active_row(&tab.app.host_tasks).cloned() else {
                return;
            };
            let Some(session) = row
                .record
                .as_ref()
                .and_then(|record| record.session_id.clone())
            else {
                report(
                    &mut tab.app,
                    "The Host task session is still being prepared",
                );
                return;
            };
            if let Some(index) = tabs
                .iter()
                .position(|tab| tab.is_remote_session(Some(&row.host), &session))
            {
                tabs[*active].app.host_tasks.panel = None;
                tabs[index].app.host_tasks.managed_task_id = Some(row.id().to_owned());
                *active = index;
                return;
            }
            let tab = &mut tabs[*active];
            let next = *next_tab_id;
            *next_tab_id += 1;
            open_task_session(tab, hosts, row, session, next, event_tx);
        }
        TaskAction::Cancel => {
            let Some(row) = active_row(&tab.app.host_tasks).cloned() else {
                return;
            };
            let client = hosts.client_for(&row.host);
            event(event_tx.clone(), tab.id, async move {
                match async { client?.cancel_host_task(row.id()).await }.await {
                    Ok(record) => Event::Updated {
                        row: Box::new(TaskRow {
                            record: Some(record),
                            ..row
                        }),
                        observation: Observation::Progress,
                        interactions: None,
                    },
                    Err(error) => Event::Notice(Err(error)),
                }
            });
        }
        TaskAction::Retry => {
            let Some(row) = active_row(&tab.app.host_tasks).filter(|row| row.can_retry()) else {
                return;
            };
            let Some(receipt) = row.receipt.clone() else {
                return;
            };
            let client = hosts.client_for(&row.host);
            let retain = RetainOrigin::from_tab(tab, hosts);
            tab.app.host_tasks.panel = Some(Panel::Loading("Retrying approved task…"));
            let generation = tab.app.host_tasks.next_request();
            event(event_tx.clone(), tab.id, async move {
                let row = submit(receipt, client, retain).await;
                Event::Submitted {
                    generation: Some(generation),
                    row: Box::new(row),
                    requester: None,
                }
            });
        }
        TaskAction::Download => {
            let Some(row) = active_row(&tab.app.host_tasks).filter(|row| {
                row.record
                    .as_ref()
                    .is_some_and(|record| record.changes_available)
            }) else {
                return;
            };
            tab.app.host_tasks.panel = Some(Panel::Download {
                key: row.key(),
                directory: format!("host-task-{}", row.id()),
            });
        }
        TaskAction::Forward => {
            let Some(row) = active_row(&tab.app.host_tasks).cloned() else {
                return;
            };
            deliver_completion(tab, hosts, &row, false, event_tx);
        }
        TaskAction::Save(directory) => {
            let Some(Panel::Download { key, .. }) = tab.app.host_tasks.panel.take() else {
                return;
            };
            let client = hosts.client_for(&key.0);
            let output = resolve_download_directory(tab, &directory);
            tab.app.host_tasks.panel = Some(Panel::Detail {
                key: key.clone(),
                first_row: 0,
            });
            event(event_tx.clone(), tab.id, async move {
                let result = async {
                    let directory = output?;
                    let changes = client?.host_task_changes(&key.1).await?;
                    let saved =
                        tokio::task::spawn_blocking(move || write_changes(&directory, &changes))
                            .await??;
                    Ok(format!("Saved Host task changes in {}", saved.display()))
                }
                .await;
                Event::Notice(result)
            });
        }
        TaskAction::Command(_) => unreachable!(),
    }
}

fn command(
    tab: &mut Tab,
    hosts: &mut hosts::Hosts,
    origin: Origin,
    targets: Vec<Target>,
    arguments: &str,
    event_tx: &EventTx,
) {
    let args = arguments.trim();
    let (verb, task) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    dismiss(tab);
    match verb {
        "" => {
            if let Some((key, _)) = tab.app.host_tasks.waiting.first_key_value() {
                tab.app.host_tasks.panel = Some(Panel::Detail {
                    key: key.clone(),
                    first_row: 0,
                });
            } else {
                refresh(tab, hosts, origin.session, true, event_tx);
            }
        }
        "list" => refresh(tab, hosts, origin.session, true, event_tx),
        "hosts" => {
            let candidates = list_hosts(tab, hosts, &targets);
            read_capacity(tab, origin, candidates, None, event_tx);
        }
        "new" if !task.trim().is_empty() && !targets.is_empty() => {
            let draft = Draft {
                id: uuid::Uuid::new_v4().to_string(),
                origin,
                target: None,
                task: task.trim().to_owned(),
                reason: None,
                working_directory: String::new(),
                requester: None,
            };
            tab.app.host_tasks.panel = Some(Panel::Targets {
                draft,
                targets,
                selected: 0,
            });
        }
        "new" if targets.is_empty() => report(
            &mut tab.app,
            "Open a destination workspace with /host first",
        ),
        "purpose" if !task.trim().is_empty() => {
            let (host, description) = task
                .trim()
                .split_once(char::is_whitespace)
                .unwrap_or((task.trim(), ""));
            match hosts.set_purpose(host, description.trim()) {
                Ok(()) => report(&mut tab.app, &format!("Saved purpose for {host}")),
                Err(error) => report(&mut tab.app, &format!("{error:#}")),
            }
        }
        _ => report(
            &mut tab.app,
            "Use /host-task [list | hosts | new <task> | purpose <host> <description>]",
        ),
    }
}

fn active_row(ui: &TaskUi) -> Option<&TaskRow> {
    let Panel::Detail { key, .. } = ui.panel.as_ref()? else {
        return None;
    };
    ui.records.get(key)
}

fn dismiss(tab: &mut Tab) {
    tab.app.host_tasks.next_request();
    tab.app.host_tasks.proposal = None;
    if let Some(Panel::Confirm { approval, .. }) = tab.app.host_tasks.panel.take()
        && let Some(requester) = approval.requester
    {
        reply(
            tab,
            requester,
            Err(anyhow::anyhow!("the user declined the Host task")),
        );
    }
}

fn confirm(
    tab: &mut Tab,
    hosts: &hosts::Hosts,
    mut approval: Approval,
    trust_workspace: bool,
    event_tx: &EventTx,
) {
    approval.request.trust_workspace = trust_workspace;
    tab.app.host_tasks.panel = Some(Panel::Loading("Submitting approved task…"));
    if let Some(proposal) = tab.app.host_tasks.proposal.take() {
        tab.app.host_tasks.approved_proposal = Some(proposal);
    }
    let generation = tab.app.host_tasks.next_request();
    let client = hosts.client_for(&approval.target.host);
    let retain = RetainOrigin::from_tab(tab, hosts);
    let receipt = Receipt {
        id: approval.id,
        target_host: approval.target.host,
        request: approval.request,
        version_source: Some(approval.version_source),
        reason: approval.reason,
        model_requested: approval.requester.is_some(),
        delivered: false,
    };
    event(event_tx.clone(), tab.id, async move {
        let row = submit(receipt, client, retain).await;
        Event::Submitted {
            generation: Some(generation),
            row: Box::new(row),
            requester: approval.requester,
        }
    });
}

async fn submit(
    receipt: Receipt,
    client: Result<RemoteServerClient>,
    retain: Result<RetainOrigin>,
) -> TaskRow {
    let mut row = TaskRow {
        host: receipt.target_host.clone(),
        record: None,
        receipt: Some(receipt.clone()),
        error: None,
    };
    let result: Result<()> = async {
        let directory = receipt_directory(&receipt.request.source_session_id, &receipt.id)?;
        let persisted = receipt.clone();
        tokio::task::spawn_blocking(move || save_receipt(&directory, &persisted)).await??;
        retain?.retain().await?;
        row.record = Some(
            client?
                .host_task_submit(&receipt.id, &receipt.request)
                .await?,
        );
        Ok(())
    }
    .await;
    row.error = result.err().map(|error| format!("{error:#}"));
    row
}

fn receipt_directory(session: &str, id: &str) -> Result<PathBuf> {
    ensure!(
        uuid::Uuid::parse_str(session).is_ok() && uuid::Uuid::parse_str(id).is_ok(),
        "invalid Host task identity"
    );
    Ok(user_config_dir()?
        .join("host-task-receipts")
        .join(session)
        .join(id))
}

fn save_receipt(directory: &Path, receipt: &Receipt) -> Result<()> {
    std::fs::create_dir_all(directory)?;
    let bytes = serde_json::to_vec(receipt)?;
    if let Err(error) = write_new(directory, "receipt.json", &bytes) {
        let Some(existing) =
            read_receipt(directory, &receipt.request.source_session_id, &receipt.id)?
        else {
            return Err(error);
        };
        ensure!(
            serde_json::to_vec(&existing)? == bytes,
            "the task ID belongs to a different approved receipt"
        );
    }
    Ok(())
}

fn write_new(directory: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist_noclobber(directory.join(name))?;
    Ok(())
}

fn load_receipts(session: &str) -> Vec<Receipt> {
    if uuid::Uuid::parse_str(session).is_err() {
        return Vec::new();
    }
    let Ok(parent) =
        user_config_dir().map(|directory| directory.join("host-task-receipts").join(session))
    else {
        return Vec::new();
    };
    let Ok(items) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    items
        .filter_map(|item| {
            let item = item.ok()?;
            let id = item.file_name().into_string().ok()?;
            uuid::Uuid::parse_str(&id).ok()?;
            read_receipt(&item.path(), session, &id).ok().flatten()
        })
        .collect()
}

fn read_receipt(directory: &Path, session: &str, id: &str) -> Result<Option<Receipt>> {
    let file = match File::open(directory.join("receipt.json")) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    // Keep enough room to display older receipts with Git metadata.
    let mut receipt: Receipt = serde_json::from_reader(file.take(2 * 1024 * 1024 + 128 * 1024))?;
    ensure!(
        receipt.id == id && receipt.request.source_session_id == session,
        "the approved task receipt belongs to a different request"
    );
    receipt.delivered = directory.join("model-result.delivered").is_file();
    Ok(Some(receipt))
}

pub(crate) fn has_approved_origin(id: SessionId) -> bool {
    let Ok(parent) = user_config_dir()
        .map(|directory| directory.join("host-task-receipts").join(id.to_string()))
    else {
        return false;
    };
    std::fs::read_dir(parent).ok().is_some_and(|mut entries| {
        entries.any(|entry| entry.is_ok_and(|entry| entry.path().join("receipt.json").is_file()))
    })
}

fn refresh(
    tab: &mut Tab,
    hosts: &hosts::Hosts,
    session: String,
    interactive: bool,
    event_tx: &EventTx,
) {
    let generation = interactive.then(|| {
        tab.app.host_tasks.panel = Some(Panel::Loading("Reading Host tasks…"));
        tab.app.host_tasks.next_request()
    });
    let profiles: Vec<_> = hosts
        .autocomplete
        .iter()
        .filter(|item| item.value != "local")
        .map(|item| (item.value.clone(), hosts.client_for(&item.value)))
        .collect();
    event(event_tx.clone(), tab.id, async move {
        let local_session = session.clone();
        let receipts = tokio::task::spawn_blocking(move || load_receipts(&local_session))
            .await
            .unwrap_or_default();
        let mut queries = tokio::task::JoinSet::new();
        for (host, client) in profiles {
            let id = session.clone();
            let known = receipts.iter().any(|receipt| receipt.target_host == host);
            if !interactive && !known {
                continue;
            }
            queries.spawn(async move {
                let result = async { client?.host_tasks(Some(&id)).await }.await;
                (host, result)
            });
        }
        let mut rows: BTreeMap<_, _> = receipts
            .into_iter()
            .map(|receipt| {
                let row = TaskRow {
                    host: receipt.target_host.clone(),
                    receipt: Some(receipt),
                    record: None,
                    error: None,
                };
                (row.key(), row)
            })
            .collect();
        while let Some(result) = queries.join_next().await {
            let Ok((host, result)) = result else { continue };
            match result {
                Ok(records) => {
                    for record in records {
                        let key = (host.clone(), record.id.clone());
                        if let Some(existing) = rows.get_mut(&key) {
                            existing.record = Some(record);
                        } else {
                            rows.insert(
                                key,
                                TaskRow {
                                    host: host.clone(),
                                    record: Some(record),
                                    receipt: None,
                                    error: None,
                                },
                            );
                        }
                    }
                }
                Err(error) => {
                    for row in rows.values_mut().filter(|row| row.host == host) {
                        row.error = Some(format!("{error:#}"));
                    }
                }
            }
        }
        Event::Records {
            generation,
            rows: rows.into_values().collect(),
        }
    });
}

pub(crate) fn poll(tab: &mut Tab, hosts: &hosts::Hosts, event_tx: &EventTx) {
    if !tab.app.host_tasks.resumed
        && let Ok(origin) = origin(tab, hosts)
    {
        tab.app.host_tasks.resumed = true;
        refresh(tab, hosts, origin.session, false, event_tx);
    }
}

fn monitor(tab: &mut Tab, hosts: &hosts::Hosts, row: &TaskRow, event_tx: &EventTx) {
    let key = row.key();
    if tab
        .app
        .host_tasks
        .monitors
        .get(&key)
        .is_some_and(|handle| !handle.is_finished())
        || row
            .record
            .as_ref()
            .is_some_and(|record| record.status.is_terminal())
    {
        return;
    }
    let Ok(client) = hosts.client_for(&row.host) else {
        return;
    };
    let task = tokio::spawn(poll_task(
        client,
        tab.id,
        event_tx.clone(),
        row.clone(),
        Duration::from_secs(2),
    ));
    tab.app.host_tasks.monitors.insert(key, task);
}

async fn poll_task(
    client: RemoteServerClient,
    tab_id: usize,
    tx: EventTx,
    mut row: TaskRow,
    interval: Duration,
) {
    let id_on_host = row.id().to_owned();
    let mut last_interactions = Vec::new();
    loop {
        tokio::time::sleep(interval).await;
        if tx.is_closed() {
            return;
        }
        let (observation, interactions) = match client.observe_host_task(&id_on_host).await {
            Ok(HostTaskObservation {
                record: current,
                interactions,
            }) => {
                let progress = record_progress(&current);
                if row.record.as_ref().is_some_and(|prior| {
                    let previous = record_progress(prior);
                    progress < previous
                        || progress == previous
                            && row.error.is_none()
                            && interactions == last_interactions
                }) {
                    continue;
                }
                let terminal = current.status.is_terminal();
                let observation = if !terminal {
                    Observation::Progress
                } else if row.record.is_some() {
                    Observation::LiveCompletion
                } else {
                    // A detached source may already have attempted delivery.
                    // Only forward automatically after observing an active run.
                    Observation::RecoveredCompletion
                };
                row.record = Some(current);
                row.error = None;
                last_interactions.clone_from(&interactions);
                (observation, Some(interactions))
            }
            Err(error) => {
                let absent = row.record.is_none()
                    && error
                        .downcast_ref::<RemoteServerHttpError>()
                        .is_some_and(|http| http.status() == 404);
                if row.error.is_some() && !absent {
                    continue;
                }
                row.error = Some(format!("{error:#}"));
                if absent {
                    (Observation::Missing, None)
                } else {
                    (Observation::Progress, None)
                }
            }
        };
        if tx
            .send((
                tab_id,
                UiEvent::HostTask(Box::new(Event::Updated {
                    row: Box::new(row.clone()),
                    observation,
                    interactions,
                })),
            ))
            .is_err()
            || observation != Observation::Progress
        {
            return;
        }
    }
}

fn open_task_session(
    tab: &mut Tab,
    hosts: &hosts::Hosts,
    row: TaskRow,
    session: String,
    id: usize,
    event_tx: &EventTx,
) {
    let client = hosts.client_for(&row.host);
    let managed_task_id = row.id().to_owned();
    let name: Arc<str> = Arc::from(row.host);
    let keymap = tab.app.keymap.clone();
    let tx = event_tx.clone();
    let requester = tab.id;
    tab.app.host_tasks.panel = None;
    tab.app.status = format!("Connecting to {name}…");
    tokio::spawn(async move {
        let result = async {
            let remote = RemoteSessionMode::connect(client?, Some(name.clone()), keymap).await?;
            let workspace = remote.workspace_for_session(&session).await?;
            let path = workspace
                .as_ref()
                .map(|workspace| workspace.path.clone())
                .or_else(|| row.record.and_then(|record| record.working_directory))
                .context("task session workspace is not available")?;
            let connection = remote
                .client
                .connect_session_with_subagents(&session, None)
                .await?;
            Ok::<_, anyhow::Error>((
                path,
                ConnectedRemoteTab {
                    id,
                    remote,
                    connection,
                    workspace,
                    prefill: None,
                    history_anchor: None,
                    managed_task_id: Some(managed_task_id),
                },
            ))
        }
        .await;
        match result {
            Ok((path, connected)) => {
                let _ = tx.send((
                    requester,
                    UiEvent::HostTabOpened {
                        name,
                        path: path.into(),
                        result: Box::new(Ok(connected)),
                    },
                ));
            }
            Err(error) => {
                let _ = tx.send((
                    requester,
                    UiEvent::HostTask(Box::new(Event::Notice(Err(error)))),
                ));
            }
        }
    });
}

fn resolve_download_directory(tab: &Tab, directory: &str) -> Result<PathBuf> {
    ensure!(
        !directory.trim().is_empty(),
        "enter a local destination directory"
    );
    let directory = PathBuf::from(directory.trim());
    if directory.is_absolute() {
        return Ok(directory);
    }
    if let Some(local) = &tab.local_resources {
        return Ok(local.directory.join(directory));
    }
    Ok(std::env::current_dir()?.join(directory))
}

fn write_changes(directory: &Path, changes: &[HostTaskFileChange]) -> Result<PathBuf> {
    ensure!(
        changes.len() <= host_task_files::MAX_REVIEW_FILES,
        "Host task exceeds the review file limit"
    );
    let mut total = 0;
    let mut paths = HashSet::new();
    let decoded = changes
        .iter()
        .map(|change| {
            ensure!(
                paths.insert(&change.path) && (change.before.is_some() || change.after.is_some()),
                "invalid or duplicate Host task review entry"
            );
            let Some(content) = &change.content_base64 else {
                return Ok(None);
            };
            let expected = change
                .after
                .as_ref()
                .context("removed file has review contents")?;
            let remaining = host_task_files::MAX_REVIEW_CONTENT_BYTES - total;
            ensure!(
                content.len() <= remaining.div_ceil(3) * 4,
                "Host task exceeds the review byte limit"
            );
            let bytes = STANDARD.decode(content)?;
            ensure!(
                bytes.len() <= remaining
                    && bytes.len() as u64 == expected.bytes
                    && host_task_files::digest(&bytes) == expected.sha256,
                "Host task review contents do not match the result record"
            );
            total += bytes.len();
            Ok(Some(bytes))
        })
        .collect::<Result<Vec<_>>>()?;
    std::fs::create_dir(directory)
        .with_context(|| format!("create new review directory {}", directory.display()))?;
    let result = (|| {
        let entries = changes
            .iter()
            .zip(decoded)
            .enumerate()
            .map(|(index, (change, bytes))| {
                // A task's reported paths are metadata. Use local filenames
                // so review never modifies paths inside or outside the project.
                let content_file = if let Some(bytes) = bytes {
                    let filename = format!("{index:05}.content");
                    write_new(directory, &filename, &bytes)?;
                    Some(filename)
                } else {
                    None
                };
                Ok(serde_json::json!({
                    "path": change.path,
                    "before": change.before,
                    "after": change.after,
                    "contentFile": content_file,
                }))
            })
            .collect::<Result<Vec<_>>>()?;
        write_new(
            directory,
            "manifest.json",
            &serde_json::to_vec_pretty(&entries)?,
        )?;
        Ok(directory.to_path_buf())
    })();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(directory);
    }
    result
}

pub(crate) fn receive(
    tab_id: usize,
    next: Event,
    tabs: &mut [Tab],
    hosts: &hosts::Hosts,
    event_tx: &EventTx,
) {
    let Some(tab) = tabs.iter_mut().find(|tab| tab.id == tab_id) else {
        return;
    };
    match next {
        Event::VersionInspected {
            generation,
            result,
            draft,
            version_source,
        } => {
            if generation != tab.app.host_tasks.request_id {
                if let Some(requester) = draft.requester {
                    reply(
                        tab,
                        requester,
                        Err(anyhow::anyhow!("the user closed the Host task proposal")),
                    );
                }
                return;
            }
            tab.app.host_tasks.panel = None;
            match result {
                Ok(version) => {
                    let Draft {
                        id,
                        origin,
                        target,
                        task,
                        reason,
                        working_directory,
                        requester,
                    } = *draft;
                    let target = target.expect("choose the Host workspace before inspecting");
                    let approval = Approval {
                        id,
                        request: HostTaskRequest {
                            source_session_id: origin.session,
                            source_host: origin.host,
                            workspace: target.workspace.clone(),
                            working_directory,
                            task,
                            execution: None,
                            version: Some(version),
                            trust_workspace: false,
                            legacy_snapshot: None,
                        },
                        target,
                        version_source,
                        reason,
                        requester,
                    };
                    tab.app.host_tasks.panel = Some(Panel::Confirm {
                        approval: Box::new(approval),
                        trust: false,
                        first_row: 0,
                    });
                    tab.app.cancel_prompt_autocomplete();
                }
                Err(error) => {
                    tab.app.host_tasks.proposal = None;
                    report(&mut tab.app, &format!("{error:#}"));
                    if let Some(requester) = draft.requester {
                        reply(tab, requester, Err(error));
                    } else {
                        let selected = usize::from(matches!(
                            version_source,
                            HostTaskVersionSource::DestinationWorkspace
                        ));
                        tab.app.host_tasks.panel = Some(Panel::Version {
                            draft: *draft,
                            selected,
                        });
                    }
                }
            }
        }
        Event::Submitted {
            generation,
            row,
            requester,
        } => {
            let mut row = *row;
            let fresh = remember_row(&mut tab.app.host_tasks, &mut row);
            let status = row.status();
            let mut message = format!("Host task · {} · {status}", row.host);
            if let Some(error) = &row.error {
                message.push_str(" · ");
                message.push_str(error);
            }
            report(&mut tab.app, &message);
            if let Some(requester) = requester {
                if tab.app.host_tasks.approved_proposal == Some(proposal_id(&requester)) {
                    tab.app.host_tasks.approved_proposal = None;
                }
                if tab.app.host_tasks.proposal == Some(proposal_id(&requester)) {
                    tab.app.host_tasks.proposal = None;
                }
                let result = if let Some(error) = &row.error {
                    Err(anyhow::anyhow!(
                        "Check the approved task with /host-task. {error}"
                    ))
                } else {
                    Ok(serde_json::json!({
                        "id": row.id(),
                        "host": row.host,
                        "workspace": row.request().workspace,
                        "status": status,
                    }))
                };
                reply(tab, requester, result);
            }
            let finished_before_poll = fresh
                && row
                    .record
                    .as_ref()
                    .is_some_and(|record| record.status.is_terminal());
            if finished_before_poll {
                announce_completion(tab, &row);
                deliver_if_model_requested(tab, hosts, &row, event_tx);
            }
            if generation == Some(tab.app.host_tasks.request_id) {
                tab.app.host_tasks.panel = Some(Panel::Detail {
                    key: row.key(),
                    first_row: 0,
                });
            }
            monitor(tab, hosts, &row, event_tx);
        }
        Event::Records { generation, rows } => {
            let empty = rows.is_empty();
            for mut row in rows {
                let fresh = remember_row(&mut tab.app.host_tasks, &mut row);
                if fresh
                    && generation.is_none()
                    && row
                        .receipt
                        .as_ref()
                        .is_some_and(|receipt| !receipt.delivered)
                    && row
                        .record
                        .as_ref()
                        .is_some_and(|record| record.status.is_terminal())
                {
                    // A previous process may have sent this result just before
                    // losing its response. Explicit forwarding is available
                    // in the recovered review panel.
                    announce_completion(tab, &row);
                }
                monitor(tab, hosts, &row, event_tx);
            }
            if generation.is_some_and(|id| id == tab.app.host_tasks.request_id) {
                tab.app.host_tasks.panel = Some(Panel::List { selected: 0 });
                if empty {
                    report(&mut tab.app, "No Host tasks found for this session");
                }
            }
        }
        Event::Updated {
            row,
            observation,
            interactions,
        } => {
            let mut row = *row;
            let fresh = remember_row(&mut tab.app.host_tasks, &mut row);
            if fresh && let Some(interactions) = interactions {
                update_waiting(&mut tab.app, &row, interactions);
            }
            if observation != Observation::Progress
                && let Some(monitor) = tab.app.host_tasks.monitors.remove(&row.key())
            {
                monitor.abort();
            }
            match observation {
                Observation::Missing if row.record.is_some() => {
                    // This lookup can race a successful manual retry.
                    monitor(tab, hosts, &row, event_tx);
                }
                Observation::RecoveredCompletion
                    if fresh
                        && row
                            .receipt
                            .as_ref()
                            .is_none_or(|receipt| !receipt.delivered) =>
                {
                    announce_completion(tab, &row);
                }
                Observation::LiveCompletion if fresh => {
                    announce_completion(tab, &row);
                    deliver_if_model_requested(tab, hosts, &row, event_tx);
                }
                _ => {}
            }
        }
        Event::Capacity {
            generation,
            requester,
            source,
            mut hosts,
        } => {
            if let Some(requester) = requester {
                reply(
                    tab,
                    requester,
                    Ok(serde_json::json!({ "source": source, "hosts": hosts })),
                );
            } else if generation == Some(tab.app.host_tasks.request_id) {
                if let Some(source) = source {
                    hosts.insert(0, *source);
                }
                tab.app.host_tasks.panel = Some(Panel::Capacity {
                    hosts,
                    first_row: 0,
                });
            }
        }
        Event::Status { requester, result } => reply(tab, requester, result),
        Event::Delivered { key, result } => {
            tab.app.host_tasks.delivering.remove(&key);
            match result {
                Ok(true) => {
                    tab.app.host_tasks.delivered.insert(key);
                    report(
                        &mut tab.app,
                        "Sent the Host task result to this session's model",
                    );
                }
                Ok(false) => {}
                Err(error) => report(
                    &mut tab.app,
                    &format!("Could not confirm result delivery · {error:#}"),
                ),
            }
        }
        Event::Notice(result) => match result {
            Ok(message) => report(&mut tab.app, &message),
            Err(error) => report(&mut tab.app, &format!("{error:#}")),
        },
    }
}

fn record_progress(record: &HostTaskRecord) -> (u8, u64, bool) {
    let phase = match record.status {
        HostTaskStatus::AwaitingInput => 0,
        HostTaskStatus::Queued => 1,
        HostTaskStatus::Preparing => 2,
        HostTaskStatus::Running => 3,
        HostTaskStatus::Cancelling => 4,
        _ => 5,
    };
    // Core can record the verified working directory during the same
    // millisecond in which preparation started.
    (
        phase,
        record.updated_at_ms,
        record.working_directory.is_some(),
    )
}

fn remember_row(ui: &mut TaskUi, row: &mut TaskRow) -> bool {
    let key = row.key();
    let mut fresh = true;
    if let Some(prior) = ui.records.get(&key) {
        if let Some(old) = &prior.record
            && row
                .record
                .as_ref()
                .is_none_or(|current| record_progress(current) < record_progress(old))
        {
            row.record = Some(old.clone());
            row.error = prior.error.clone();
            fresh = false;
        }
        match (&mut row.receipt, &prior.receipt) {
            (Some(current), Some(old)) => current.delivered |= old.delivered,
            (None, Some(old)) => row.receipt = Some(old.clone()),
            _ => {}
        }
    }
    if row
        .record
        .as_ref()
        .is_some_and(|record| record.status != HostTaskStatus::Running)
    {
        ui.waiting.remove(&key);
    }
    ui.records.insert(key, row.clone());
    fresh
}

fn update_waiting(app: &mut App, row: &TaskRow, interactions: Vec<InteractionRequestMessage>) {
    let key = row.key();
    if interactions.is_empty() {
        app.host_tasks.waiting.remove(&key);
    } else if app.host_tasks.waiting.insert(key, interactions).is_none() {
        app.set_flash(
            format!(
                "Host task on {} needs a reply · /host-task",
                sanitize_single_line(&row.host)
            ),
            Duration::from_secs(4),
        );
    }
}

fn announce_completion(tab: &mut Tab, row: &TaskRow) {
    let Some(record) = &row.record else { return };
    if !tab.app.host_tasks.announced.insert(row.key()) {
        return;
    }
    let details = record
        .result
        .as_deref()
        .or(record.error.as_deref())
        .unwrap_or("");
    let header_token = match record.status {
        vanora_protocol::host_task::HostTaskStatus::Failed => "error",
        vanora_protocol::host_task::HostTaskStatus::Cancelled => "warning",
        _ => "accent",
    };
    tab.app.finish_streaming_thinking();
    tab.app.finish_assistant_markdown();
    tab.app.transcript.separate_message();
    tab.app.transcript.push_theme_style(
        header_token,
        None,
        &format!("◆ Host task · {} · {}", row.host, row.status()),
    );
    let body = sanitize_terminal_text(details.trim());
    if !body.is_empty() {
        tab.app.transcript.push('\n');
        tab.app.transcript.push_str(&body);
    }
    if record.changes_available {
        tab.app.transcript.push('\n');
        tab.app
            .transcript
            .push_theme_style("muted", None, "Review files with /host-task.");
    }
    tab.app.transcript.push('\n');
    tab.app.follow_stream_output();
    report(
        &mut tab.app,
        &format!("Host task · {} · {}", row.host, row.status()),
    );
}

fn deliver_if_model_requested(
    tab: &mut Tab,
    hosts: &hosts::Hosts,
    row: &TaskRow,
    event_tx: &EventTx,
) {
    if row
        .receipt
        .as_ref()
        .is_some_and(|receipt| receipt.model_requested && !receipt.delivered)
    {
        deliver_completion(tab, hosts, row, true, event_tx);
    }
}

fn deliver_completion(
    tab: &mut Tab,
    hosts: &hosts::Hosts,
    row: &TaskRow,
    automatic: bool,
    event_tx: &EventTx,
) {
    use vanora_protocol::host_task::HostTaskCompletion;
    let Some(record) = &row.record else { return };
    if !record.status.is_terminal() {
        report(&mut tab.app, "The Host task is still in progress");
        return;
    }
    let key = row.key();
    if row
        .receipt
        .as_ref()
        .is_some_and(|receipt| receipt.delivered)
        || tab.app.host_tasks.delivered.contains(&key)
    {
        report(
            &mut tab.app,
            "This session already received the Host task result",
        );
        return;
    }
    if !tab.app.host_tasks.delivering.insert(key.clone()) {
        return;
    }
    let completion = HostTaskCompletion {
        host: row.host.clone(),
        id: record.id.clone(),
        working_directory: record.working_directory.clone(),
        status: record.status,
        result: record.result.clone(),
        error: record.error.clone(),
        changes_available: record.changes_available,
    };
    let destination = RetainOrigin::from_tab(tab, hosts);
    let queue = tab.queue_control.clone();
    let stored = row
        .receipt
        .as_ref()
        .map(|receipt| receipt_directory(&receipt.request.source_session_id, &receipt.id));
    event(event_tx.clone(), tab.id, async move {
        let result = async {
            let stored = stored.transpose()?;
            let _delivery_lock = if let Some(directory) = stored.clone() {
                let lock =
                    tokio::task::spawn_blocking(move || claim_delivery(&directory, automatic))
                        .await??;
                let Some(lock) = lock else { return Ok(false) };
                Some(lock)
            } else {
                None
            };
            match destination? {
                RetainOrigin::Local(_) => queue
                    .context("source session has no agent queue")?
                    .send_background_input(completion.background_message())?,
                RetainOrigin::Remote(client, id) => {
                    client
                        .publish_host_task_completion(&id, &completion)
                        .await?;
                }
            }
            if let Some(directory) = stored {
                tokio::task::spawn_blocking(move || {
                    write_new(&directory, "model-result.delivered", b"")
                })
                .await??;
            }
            Ok(true)
        }
        .await;
        Event::Delivered { key, result }
    });
}

fn claim_delivery(directory: &Path, automatic: bool) -> Result<Option<File>> {
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(directory.join("model-result.lock"))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let attempted = "model-result.attempted";
    if directory.join("model-result.delivered").is_file()
        || automatic && directory.join(attempted).is_file()
    {
        return Ok(None);
    }
    if !directory.join(attempted).is_file() {
        write_new(directory, attempted, b"")?;
    }
    Ok(Some(lock))
}

fn report(app: &mut App, text: &str) {
    let text = sanitize_single_line(text);
    app.status.clone_from(&text);
    app.set_flash(text, Duration::from_secs(4));
}

fn checkout_path(workspace: &str, id: &str) -> String {
    let windows = workspace.starts_with('\\')
        || workspace
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
            && workspace.as_bytes().get(1) == Some(&b':');
    let (workspace, separator) = if windows {
        (workspace.trim_end_matches(['/', '\\']), '\\')
    } else {
        (workspace.trim_end_matches('/'), '/')
    };
    format!("{workspace}{separator}.vanora{separator}host-tasks{separator}{id}{separator}checkout")
}

pub(crate) fn handle_key(app: &mut App, key: KeyEvent) -> Option<Action> {
    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        return None;
    }
    let ui = &mut app.host_tasks;
    let panel = ui.panel.as_mut()?;
    if key.code == KeyCode::Esc {
        return Some(Action::HostTask(TaskAction::Dismiss));
    }
    let action = match panel {
        Panel::Loading(_) => None,
        Panel::Targets {
            targets, selected, ..
        } => {
            if key.code == KeyCode::Enter {
                Some(TaskAction::Target(*selected))
            } else {
                move_selection(selected, targets.len(), key.code);
                None
            }
        }
        Panel::Directory(_) if key.code == KeyCode::Enter => Some(TaskAction::ChooseVersion),
        Panel::Directory(draft) => {
            edit_text(&mut draft.working_directory, &key);
            None
        }
        Panel::Version { selected, .. } => {
            if key.code == KeyCode::Enter {
                let version = if *selected == 0 {
                    HostTaskVersionSource::SourceWorkspace
                } else {
                    HostTaskVersionSource::DestinationWorkspace
                };
                Some(TaskAction::InspectVersion(version))
            } else {
                move_selection(selected, 2, key.code);
                None
            }
        }
        Panel::Confirm {
            trust, first_row, ..
        } => match key.code {
            KeyCode::Enter => Some(TaskAction::Confirm(*trust)),
            KeyCode::Char('t' | 'T') => {
                *trust = !*trust;
                None
            }
            _ => {
                move_scroll(first_row, key.code);
                None
            }
        },
        Panel::List { selected } => {
            if key.code == KeyCode::Enter {
                Some(TaskAction::Show(*selected))
            } else {
                move_selection(selected, ui.records.len(), key.code);
                None
            }
        }
        Panel::Detail { first_row, .. } => match key.code {
            KeyCode::Enter => Some(TaskAction::Open),
            KeyCode::Char('c' | 'C') => Some(TaskAction::Cancel),
            KeyCode::Char('r' | 'R') => Some(TaskAction::Retry),
            KeyCode::Char('d' | 'D') => Some(TaskAction::Download),
            KeyCode::Char('m' | 'M') => Some(TaskAction::Forward),
            KeyCode::Char('b' | 'B') => Some(TaskAction::Details),
            _ => {
                move_scroll(first_row, key.code);
                None
            }
        },
        Panel::Download { directory, .. } if key.code == KeyCode::Enter => {
            Some(TaskAction::Save(directory.clone()))
        }
        Panel::Download { directory, .. } => {
            edit_text(directory, &key);
            None
        }
        Panel::Capacity { first_row, .. } => {
            move_scroll(first_row, key.code);
            None
        }
    };
    Some(action.map_or(Action::None, Action::HostTask))
}

pub(crate) fn handle_paste(app: &mut App, pasted: &str) -> bool {
    let Some(panel) = app.host_tasks.panel.as_mut() else {
        return false;
    };
    let input = match panel {
        Panel::Directory(draft) => &mut draft.working_directory,
        Panel::Download { directory, .. } => directory,
        _ => return true,
    };
    let pasted = pasted.trim();
    if !pasted.contains(['\r', '\n', '\0']) && pasted.len() <= 8192 {
        input.clear();
        input.push_str(pasted);
    }
    true
}

pub(crate) fn clipboard_directory(app: &App) -> Option<(&str, bool)> {
    match app.host_tasks.panel.as_ref()? {
        Panel::Directory(draft) => Some((&draft.working_directory, false)),
        Panel::Download { directory, .. } => Some((directory, true)),
        _ => None,
    }
}

pub(crate) fn diagnostics(app: &App) -> impl Iterator<Item = &str> {
    let messages: Vec<_> = match &app.host_tasks.panel {
        Some(Panel::Detail { key, .. }) => app
            .host_tasks
            .records
            .get(key)
            .into_iter()
            .flat_map(TaskRow::diagnostics)
            .collect(),
        Some(Panel::Capacity { hosts, .. }) => hosts
            .iter()
            .filter(|candidate| candidate.capacity.is_none())
            .filter_map(|candidate| candidate.error.as_deref())
            .collect(),
        _ => Vec::new(),
    };
    messages.into_iter()
}

fn edit_text(text: &mut String, key: &KeyEvent) {
    match key.code {
        KeyCode::Backspace => {
            text.pop();
        }
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => text.clear(),
        KeyCode::Char(character)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                && !character.is_control()
                && text.len() < 8192 =>
        {
            text.push(character)
        }
        _ => {}
    }
}

fn move_selection(selected: &mut usize, count: usize, key: KeyCode) {
    *selected = match key {
        KeyCode::Up => selected.saturating_sub(1),
        KeyCode::Down => selected.saturating_add(1),
        KeyCode::PageUp => selected.saturating_sub(8),
        KeyCode::PageDown => selected.saturating_add(8),
        _ => *selected,
    }
    .min(count.saturating_sub(1));
}

fn move_scroll(row: &mut usize, key: KeyCode) {
    *row = match key {
        KeyCode::Up => row.saturating_sub(1),
        KeyCode::Down => row.saturating_add(1),
        KeyCode::PageUp => row.saturating_sub(10),
        KeyCode::PageDown => row.saturating_add(10),
        KeyCode::Home => 0,
        _ => *row,
    };
}

pub(crate) fn render(app: &App, width: u16, max_rows: usize) -> Vec<Line<'static>> {
    use crate::widgets::text;
    let Some(panel) = app.host_tasks.panel.as_ref() else {
        return Vec::new();
    };
    let width = usize::from(width);
    let row = |style: &'static str, value: &str| {
        Line::from(text::span(
            theme::fg(style),
            text::clip_text(&sanitize_single_line(value), width),
        ))
    };
    let choose = |selected, text: &str| {
        row(
            if selected { "accent" } else { "text" },
            &format!("{} {text}", if selected { "›" } else { " " }),
        )
    };
    let mut output = vec![Line::default(), row("accent", "── Host tasks ──")];
    let visible = max_rows.saturating_sub(output.len()).clamp(1, 7);
    let mut detail = Vec::new();
    let mut scroll = None;
    let footer = match panel {
        Panel::Loading(message) => {
            output.push(row("text", message));
            "Esc close"
        }
        Panel::Targets {
            targets, selected, ..
        } => {
            for (index, target) in targets
                .iter()
                .enumerate()
                .skip(selected.saturating_sub(visible - 1))
                .take(visible)
            {
                output.push(choose(
                    index == *selected,
                    &format!("{} · {}", target.host, target.workspace),
                ));
            }
            "↑/↓ select workspace · Enter continue · Esc cancel"
        }
        Panel::Directory(draft) => {
            if let Some(target) = &draft.target {
                output.push(row(
                    "text",
                    &format!("{} · {}", target.host, target.workspace),
                ));
            }
            output.push(row(
                "text",
                &format!(
                    "Working directory within target workspace  {}",
                    draft.working_directory
                ),
            ));
            "Enter continue · Empty uses workspace root · Ctrl+U clear · Esc cancel"
        }
        Panel::Version { selected, .. } => {
            let options = [
                "Match files in the source workspace",
                "Use files prepared on the destination Host",
            ];
            for (index, option) in options
                .into_iter()
                .enumerate()
                .skip(selected.saturating_sub(visible - 1))
                .take(visible)
            {
                output.push(choose(index == *selected, option));
            }
            "↑/↓ select version source · Enter check version · Esc cancel"
        }
        Panel::Confirm {
            approval,
            trust,
            first_row,
        } => {
            output.push(row(
                "text",
                &format!("{} · {}", approval.target.host, approval.target.workspace),
            ));
            output.push(row(
                "text",
                &format!(
                    "Project resources  {}",
                    if *trust {
                        "Trust for this task"
                    } else {
                        "Restricted"
                    }
                ),
            ));
            detail.push(format!(
                "Checkout  {}",
                checkout_path(&approval.target.workspace, &approval.id)
            ));
            detail.push(format!(
                "Working directory in checkout  {}",
                relative_directory_label(&approval.request.working_directory)
            ));
            detail.push(format!("Task  {}", approval.request.task));
            if let Some(reason) = &approval.reason {
                detail.push(format!("Why this Host  {reason}"));
            }
            let version_source = match approval.version_source {
                HostTaskVersionSource::SourceWorkspace => "Source workspace",
                HostTaskVersionSource::DestinationWorkspace => "Destination workspace",
                HostTaskVersionSource::Expected { .. } => "Provided version",
            };
            detail.push(format!("Version source  {version_source}"));
            if let Some(version) = &approval.request.version {
                detail.extend(version_lines("Expected", version));
            }
            output.push(row(
                "dim",
                "The target verifies its prepared files. Only version metadata is sent.",
            ));
            scroll = Some(*first_row);
            "Enter approve and run · T change task trust · ↑/↓ scroll · Esc decline"
        }
        Panel::List { selected } => {
            for (index, (key, task)) in app
                .host_tasks
                .records
                .iter()
                .enumerate()
                .skip(selected.saturating_sub(visible - 1))
                .take(visible)
            {
                let status = if app.host_tasks.waiting.contains_key(key) {
                    "needs a reply"
                } else {
                    task.status()
                };
                output.push(choose(
                    index == *selected,
                    &format!("{} · {status} · {}", task.host, task.request().task),
                ));
            }
            if app.host_tasks.records.is_empty() {
                output.push(row("text", "No tasks for this session"));
            }
            "↑/↓ select · Enter details · Esc close"
        }
        Panel::Detail { key, first_row } => {
            let waiting = app.host_tasks.waiting.get(key);
            if let Some(task) = app.host_tasks.records.get(key) {
                output.push(row("text", &format!("{} · {}", task.host, task.status())));
                if let Some(requests) = waiting {
                    for interaction in requests.iter().take(3) {
                        output.push(row("warning", &interaction_summary(&interaction.kind)));
                    }
                    if requests.len() > 3 {
                        output.push(row(
                            "warning",
                            &format!("{} more requests", requests.len() - 3),
                        ));
                    }
                }
                detail.push(format!("Task  {}", task.request().task));
                detail.push(format!("Target workspace  {}", task.request().workspace));
                if let Some(version) = &task.request().version {
                    detail.extend(version_lines("Expected", version));
                }
                if let Some(record) = &task.record {
                    detail.push(format!("Checkout  {}", record.checkout));
                    if let Some(directory) = &record.working_directory {
                        detail.push(format!("Working directory  {directory}"));
                    }
                    if let Some(version) = &record.observed_version {
                        detail.extend(version_lines("Observed", version));
                    }
                    if let Some(session) = &record.session_id {
                        detail.push(format!("Session  {session}"));
                    }
                    if let Some(result) = &record.result {
                        detail.extend(result.lines().map(str::to_owned));
                    }
                }
                detail.extend(task.diagnostics().flat_map(str::lines).map(str::to_owned));
            }
            scroll = Some(*first_row);
            if waiting.is_some() {
                "Enter respond in task session · C cancel · B list"
            } else {
                "Enter open session · C cancel · R retry · D download · M send result to model · B list"
            }
        }
        Panel::Download { directory, .. } => {
            output.push(row(
                "text",
                &format!("New local review directory  {directory}"),
            ));
            "Enter save review files · Ctrl+U clear · Esc close"
        }
        Panel::Capacity { hosts, first_row } => {
            for candidate in hosts {
                detail.extend(capacity_lines(candidate));
            }
            scroll = Some(*first_row);
            "↑/↓ scroll · Esc close"
        }
    };
    if let Some(first) = scroll {
        let raw: Vec<_> = detail
            .iter()
            .map(|line| Line::raw(sanitize_single_line(line)))
            .collect();
        let mut lines = text::wrap_lines(&raw, width);
        if !lines.is_empty() {
            // Let context that no longer fits above the details scroll with them.
            let pinned = max_rows.saturating_sub(1).max(2);
            if output.len() > pinned {
                let mut context = output.split_off(pinned);
                context.append(&mut lines);
                lines = context;
            }
            let max = max_rows.saturating_sub(output.len()).clamp(1, 11);
            let first = first.min(lines.len().saturating_sub(max));
            output.extend(lines.into_iter().skip(first).take(max));
        }
    }
    output.push(row("dim", footer));
    output
}

fn interaction_summary(kind: &InteractionKind) -> String {
    match kind {
        InteractionKind::Question { question, .. } => format!("Question · {question}"),
        InteractionKind::Permission {
            tool_name, reason, ..
        } => {
            if let Some(reason) = reason {
                format!("Permission for {tool_name} · {reason}")
            } else {
                format!("Permission for {tool_name}")
            }
        }
        InteractionKind::PlanApproval { .. } => "Plan approval required".to_owned(),
        InteractionKind::HostCoordination { .. } => "Host task review required".to_owned(),
    }
}

fn capacity_lines(candidate: &CandidateCapacity) -> Vec<String> {
    let target = &candidate.target;
    let mut lines = vec![format!("{} · {}", target.host, target.workspace)];
    if let Some(purpose) = &target.purpose {
        lines.push(format!("  {purpose}"));
    }
    let Some(capacity) = &candidate.capacity else {
        lines.push(format!(
            "  Unavailable · {}",
            candidate.error.as_deref().unwrap_or("no sample")
        ));
        return lines;
    };
    let age = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .map_or(0, |now| {
            (now.as_millis() as u64).saturating_sub(capacity.sampled_at_ms) / 1000
        });
    lines.push(format!(
        "  {} {} · Sampled {age}s ago",
        capacity.operating_system, capacity.architecture
    ));
    lines.push(format!(
        "  {} · {} logical cores · {} physical cores · CPU busy {}",
        capacity.cpu_model.as_deref().unwrap_or("CPU unknown"),
        value(capacity.logical_cores),
        value(capacity.physical_cores),
        capacity
            .cpu_busy_percent
            .map_or_else(|| "unknown".to_owned(), |percent| format!("{percent}%")),
    ));
    lines.push(format!(
        "  RAM {} available / {} total · Disk {} available",
        bytes_label(capacity.available_memory_bytes),
        bytes_label(capacity.total_memory_bytes),
        bytes_label(capacity.available_disk_bytes),
    ));
    if let Some(gpus) = &capacity.gpus {
        lines.extend(gpus.iter().map(|gpu| {
            format!(
                "  GPU {} · VRAM {}",
                gpu.name,
                bytes_label(gpu.dedicated_memory_bytes)
            )
        }));
    } else {
        lines.push("  GPU inventory unavailable".to_owned());
    }
    if let Some(tasks) = &capacity.tasks {
        lines.push(format!(
            "  Tasks {} running · {} queued",
            tasks.running, tasks.queued
        ));
    }
    if capacity.file_only_host_tasks {
        lines.push("  Delegated tools · file operations".to_owned());
    }
    for timing in &capacity.recent_tasks {
        lines.push(format!(
            "  {} · {}ms preparation · {}ms execution",
            timing.task, timing.preparation_ms, timing.execution_ms
        ));
    }
    lines
}

fn value<T: ToString>(value: Option<T>) -> String {
    value.map_or_else(|| "unknown".to_owned(), |value| value.to_string())
}

fn bytes_label(bytes: Option<u64>) -> String {
    bytes.map_or_else(
        || "unknown".to_owned(),
        |bytes| format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64),
    )
}

fn relative_directory_label(path: &str) -> &str {
    if path.is_empty() { "." } else { path }
}

fn version_lines(label: &str, version: &HostTaskVersion) -> [String; 2] {
    [
        format!(
            "{label} files  {} files · {} bytes",
            version.files, version.bytes
        ),
        format!("{label} SHA-256  {}", version.sha256),
    ]
}

#[cfg(test)]
mod tests;
