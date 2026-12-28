//! The Core a tab's conversation runs in, the parameters of its connection worker, config
//! directories and project trust.

use super::*;
use tokio::io::AsyncReadExt;
use vanora_core::protocol::MAX_SESSION_IMPORT_BYTES;
use vanora_core::runtime::ImageContent;

/// Which Core runs a tab's conversation and how to reach it. Every tab is a
/// client of a Core: the shared Core on this machine, one this process hosts,
/// or one on a named host.
pub(crate) type SessionMode = RemoteSessionMode;

#[derive(Clone, Default)]
pub(crate) struct RemoteModelCatalog {
    pub(crate) items: Vec<PromptAutocompleteItem>,
    pub(crate) scoped_options: Vec<ScopedModelOption>,
}

#[derive(Clone)]
pub(crate) struct RemoteSessionMode {
    pub(crate) host: Option<Arc<str>>,
    pub(crate) peer: RemotePeer,
    pub(crate) access: RemoteAccess,
    pub(crate) model_catalog: Arc<std::sync::Mutex<Arc<RemoteModelCatalog>>>,
    pub(crate) keymap: keymap::KeymapCell,
    /// Set when the Core runs on this machine: the shared Core or one this
    /// process hosts. Such a Core sees the same files as this terminal.
    pub(crate) local: Option<LocalCoreInfo>,
}

pub(crate) enum RemoteTabTarget {
    New,
    Resume {
        target: SessionResumeTarget,
        anchor: Option<EntryId>,
    },
    Import(PathBuf),
    Branch(SessionId, BranchPoint),
}

async fn read_session_import(path: &Path) -> Result<Vec<u8>> {
    let metadata = tokio::fs::metadata(path)
        .await
        .with_context(|| format!("read session export {}", path.display()))?;
    anyhow::ensure!(metadata.is_file(), "session export must be a regular file");
    let limit = MAX_SESSION_IMPORT_BYTES as u64;
    anyhow::ensure!(
        metadata.len() <= limit,
        "session export exceeds the {limit}-byte import limit"
    );

    let file = tokio::fs::File::open(path)
        .await
        .with_context(|| format!("open session export {}", path.display()))?;
    let mut jsonl = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut jsonl)
        .await
        .with_context(|| format!("read session export {}", path.display()))?;
    anyhow::ensure!(
        jsonl.len() <= MAX_SESSION_IMPORT_BYTES,
        "session export exceeds the {limit}-byte import limit"
    );
    Ok(jsonl)
}

/// How this terminal talks to a Core. It always asks for the agent's
/// warnings and edit previews, which the Core sends only to clients that ask.
/// With owner access it also coordinates host tasks, which a session grant
/// cannot. A tab that reconnects to a restarted shared Core configures its
/// fresh connection the same way.
///
/// Every tab on a Core clones this client, so all of them follow their
/// conversations over the one connection it holds. A client that already has
/// one, like that of another tab on the same host, keeps it.
pub(crate) fn terminal_client(peer: RemotePeer, owner_access: bool) -> RemotePeer {
    let connection = peer.shared_connection().cloned().unwrap_or_default();
    let peer = peer
        .with_shared_connection(connection)
        .with_vanora_extensions();
    if owner_access {
        peer.with_host_coordination()
    } else {
        peer
    }
}

impl RemoteSessionMode {
    pub(crate) async fn connect(
        peer: RemotePeer,
        host: Option<Arc<str>>,
        keymap: keymap::KeymapCell,
    ) -> Result<Self> {
        let access = peer.access().await?;
        let peer = terminal_client(peer, access.session_id().is_none());
        let model_catalog = if !access.is_view_only()
            && let Ok(Ok(models)) = time::timeout(Duration::from_secs(5), peer.list_models()).await
        {
            remote_model_catalog(models)
        } else {
            RemoteModelCatalog::default()
        };
        Ok(Self {
            host,
            peer,
            access,
            model_catalog: Arc::new(std::sync::Mutex::new(Arc::new(model_catalog))),
            keymap,
            local: None,
        })
    }

    pub(crate) async fn open_tab(
        &self,
        id: usize,
        session_id: &str,
        event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
    ) -> Result<Tab> {
        let workspace = self.workspace_for_session(session_id).await?;
        let connection = self
            .peer
            .connect_session_with_subagents(session_id, None)
            .await?;
        Ok(Tab::new_remote(
            id, connection, self, workspace, None, event_tx,
        ))
    }

    pub(crate) async fn workspace_for_session(
        &self,
        id: &str,
    ) -> Result<Option<vanora_core::protocol::workspace::WorkspaceTrustStatus>> {
        if self.access.session_id().is_some() {
            return Ok(None);
        }
        match self.peer.session_workspace(id).await {
            Ok(workspace) => Ok(Some(workspace)),
            // An older Core can still open sessions through its original routes.
            Err(error)
                if error
                    .downcast_ref::<vanora_core::remote::RemoteServerHttpError>()
                    .is_some_and(|error| error.status() == 404) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    async fn new_session_id(&self, workspace: Option<&str>) -> Result<String> {
        let workspace =
            workspace.or_else(|| self.local.as_ref().map(|local| local.workspace.as_str()));
        match (self.access.session_id(), workspace) {
            (Some(id), _) => Ok(id.to_owned()),
            (None, Some(workspace)) => {
                let launch = self.local.as_ref().map_or(&[][..], |local| &local.launch);
                self.peer
                    .create_workspace_session_with_launch(workspace, launch)
                    .await
            }
            (None, None) => self.peer.create_session().await,
        }
    }

    pub(crate) fn request_tab(
        &self,
        target: RemoteTabTarget,
        requester: &Tab,
        next_tab_id: &mut usize,
        event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    ) {
        let id = *next_tab_id;
        *next_tab_id += 1;
        let workspace = requester.remote_workspace.clone();
        let requester = requester.id;
        let remote = self.clone();
        let event_tx = event_tx.clone();
        tokio::spawn(async move {
            let planned = async {
                let mut prefill = None;
                let mut history_anchor = None;
                let importing = matches!(&target, RemoteTabTarget::Import(_));
                let new_conversation = matches!(&target, RemoteTabTarget::New);
                let resume = matches!(&target, RemoteTabTarget::Resume { .. });
                let session_id = match target {
                    RemoteTabTarget::New => remote.new_session_id(workspace.as_deref()).await?,
                    // This machine's Core reads the file itself, without the
                    // upload limit, as the terminal did when it imported.
                    RemoteTabTarget::Import(path) if remote.local.is_some() => {
                        let path = std::path::absolute(&path)
                            .with_context(|| format!("locate session export {}", path.display()))?;
                        remote.peer.import_session_file(&path).await?
                    }
                    RemoteTabTarget::Import(path) => {
                        let jsonl = read_session_import(&path).await?;
                        remote.peer.import_session_jsonl(jsonl).await?
                    }
                    RemoteTabTarget::Branch(id, point) => {
                        let entry = match point {
                            BranchPoint::Current => None,
                            BranchPoint::Before(entry) => Some(entry.to_string()),
                        };
                        let fork = remote
                            .peer
                            .fork_session(&id.to_string(), entry.as_deref(), None)
                            .await?;
                        let images = fork
                            .selected_images
                            .into_iter()
                            .map(serde_json::from_value::<ImageContent>)
                            .collect::<std::result::Result<Vec<_>, _>>()?;
                        prefill = Some(BranchPrefill::new(fork.selected_text, images)?);
                        fork.session_id
                    }
                    RemoteTabTarget::Resume { target, anchor } => {
                        history_anchor = anchor;
                        match target {
                            SessionResumeTarget::Id(id) => id.to_string(),
                            SessionResumeTarget::Prefix(prefix) => {
                                // A prefix names any session this machine
                                // saved; on another host, one of the folder's.
                                let ids =
                                    match workspace.as_deref().filter(|_| remote.local.is_none()) {
                                        Some(path) => remote
                                            .peer
                                            .list_workspace_sessions(path)
                                            .await?
                                            .into_iter()
                                            .map(|item| item.session_id)
                                            .collect(),
                                        None => remote.peer.list_sessions().await?,
                                    };
                                resolve_session_prefix(
                                    &prefix,
                                    ids.iter().filter_map(|id| id.parse().ok()),
                                )?
                                .to_string()
                            }
                        }
                    }
                };
                let workspace = remote.workspace_for_session(&session_id).await?;
                Ok::<_, anyhow::Error>(PendingRemoteTab {
                    id,
                    remote,
                    session_id,
                    workspace,
                    prefill,
                    history_anchor,
                    importing,
                    new_conversation,
                    resume,
                })
            }
            .await;
            match planned {
                Ok(plan) if plan.workspace_review().is_some() => {
                    let _ = event_tx
                        .send((requester, UiEvent::RemoteTabWorkspaceReview(Box::new(plan))));
                }
                Ok(plan) => {
                    send_remote_tab_result(&event_tx, requester, plan.attach(None).await);
                }
                Err(error) => send_remote_tab_result(&event_tx, requester, Err(error)),
            }
        });
    }
}

pub(crate) struct PendingRemoteTab {
    id: usize,
    remote: RemoteSessionMode,
    session_id: String,
    workspace: Option<vanora_core::protocol::workspace::WorkspaceTrustStatus>,
    prefill: Option<BranchPrefill>,
    history_anchor: Option<EntryId>,
    importing: bool,
    /// A conversation this tab creates, which takes the launch options.
    new_conversation: bool,
    /// A saved conversation being reopened; when the request comes from a fresh new tab, that
    /// tab takes the resumed conversation instead of opening another tab beside it.
    resume: bool,
}

impl PendingRemoteTab {
    #[cfg(test)]
    pub(crate) fn for_test(path: &str) -> Self {
        Self {
            id: 1,
            remote: RemoteSessionMode {
                host: None,
                peer: RemotePeer::new("http://127.0.0.1:1", "tok").unwrap(),
                access: RemoteAccess::Owner,
                model_catalog: Arc::new(std::sync::Mutex::new(Arc::new(
                    RemoteModelCatalog::default(),
                ))),
                keymap: keymap::KeymapCell::default(),
                local: Some(LocalCoreInfo {
                    shared: None,
                    overrides: LaunchOverrides::default(),
                    launch: Vec::new(),
                    workspace: String::new(),
                }),
            },
            session_id: SessionId::new().to_string(),
            workspace: Some(vanora_core::protocol::workspace::WorkspaceTrustStatus {
                path: path.to_owned(),
                trusted: None,
            }),
            prefill: None,
            history_anchor: None,
            importing: false,
            new_conversation: false,
            resume: false,
        }
    }

    /// The folder on this machine to review before the tab opens. The Core of
    /// another computer takes that decision from no terminal but its own, and
    /// opens the folder in restricted mode until then.
    pub(crate) fn workspace_review(&self) -> Option<&str> {
        let workspace = self.workspace.as_ref()?;
        (self.remote.local.is_some() && workspace.trusted.is_none())
            .then_some(workspace.path.as_str())
    }

    pub(crate) fn confirm(
        self,
        trusted: bool,
        requester: usize,
        event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
    ) {
        tokio::spawn(async move {
            send_remote_tab_result(&event_tx, requester, self.attach(Some(trusted)).await);
        });
    }

    async fn attach(mut self, decision: Option<bool>) -> Result<ConnectedRemoteTab> {
        if let Some(trusted) = decision
            && let Some(workspace) = self.workspace.as_mut()
        {
            *workspace = self
                .remote
                .peer
                .set_host_workspace_trust(&workspace.path, trusted)
                .await?;
        }
        let connection = self
            .remote
            .peer
            .connect_session_with_subagents(&self.session_id, None)
            .await;
        let connection = if self.importing {
            connection
                .with_context(|| format!("Session {} was imported and saved", self.session_id))
        } else {
            connection
        }?;
        Ok(ConnectedRemoteTab {
            id: self.id,
            remote: self.remote,
            connection,
            workspace: self.workspace,
            prefill: self.prefill,
            history_anchor: self.history_anchor,
            managed_task_id: None,
            new_conversation: self.new_conversation,
            imported: self.importing,
            resumes_fresh_tab: self.resume,
        })
    }
}

fn send_remote_tab_result(
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    requester: usize,
    result: Result<ConnectedRemoteTab>,
) {
    let _ = event_tx.send((
        requester,
        UiEvent::RemoteTabReady {
            result: Box::new(result.map_err(|error| format!("{error:#}"))),
        },
    ));
}

pub(crate) struct ConnectedRemoteTab {
    pub(crate) id: usize,
    pub(crate) remote: RemoteSessionMode,
    pub(crate) connection: RemoteSessionConnection,
    pub(crate) workspace: Option<vanora_core::protocol::workspace::WorkspaceTrustStatus>,
    pub(crate) prefill: Option<BranchPrefill>,
    pub(crate) history_anchor: Option<EntryId>,
    pub(crate) managed_task_id: Option<String>,
    /// A conversation the tab created, which takes this terminal's launch
    /// options when its Core runs on this machine.
    pub(crate) new_conversation: bool,
    /// An imported conversation, which only takes the permissions from them.
    pub(crate) imported: bool,
    /// A saved conversation reopening, which may replace a fresh new tab in place.
    pub(crate) resumes_fresh_tab: bool,
}

pub(crate) struct BranchPrefill {
    text: Option<String>,
    images: Vec<RawImageContent>,
}

impl BranchPrefill {
    fn new(text: Option<String>, images: Vec<ImageContent>) -> Result<Self> {
        let images = images
            .into_iter()
            .map(|image| {
                let bytes = STANDARD
                    .decode(image.data)
                    .context("decode forked prompt image")?;
                RawImageContent::from_image_bytes(&bytes)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { text, images })
    }

    pub(crate) fn install(self, app: &mut App) {
        if let Some(text) = self.text {
            app.set_prompt(text);
        }
        app.pending_images = self.images;
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum SessionResumeTarget {
    Id(SessionId),
    Prefix(String),
}

pub(crate) fn resolve_session_prefix(
    prefix: &str,
    ids: impl IntoIterator<Item = SessionId>,
) -> Result<SessionId> {
    let normalized = prefix.to_ascii_lowercase();
    let mut matches = ids
        .into_iter()
        .filter(|id| id.to_string().starts_with(&normalized));
    let Some(id) = matches.next() else {
        bail!("no session matches {prefix:?}");
    };
    if matches.next().is_some() {
        bail!("session ID prefix {prefix:?} is ambiguous. Enter more characters");
    }
    Ok(id)
}

impl RemoteSessionMode {
    /// Open a new conversation in `workspace`, or the Core's default folder.
    /// A Core on this machine applies this terminal's launch options to it.
    pub(crate) async fn create_tab(
        &self,
        id: usize,
        workspace: Option<&str>,
        event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
    ) -> Result<Tab> {
        let session_id = self.new_session_id(workspace).await?;
        let tab = self.open_tab(id, &session_id, event_tx).await?;
        if let Some(local) = &self.local {
            local.overrides.apply(&tab);
        }
        Ok(tab)
    }

    /// Open a saved conversation, or select the tab that already shows it.
    pub(crate) fn request_resume(
        &self,
        tabs: &mut [Tab],
        active_tab: &mut usize,
        target: SessionResumeTarget,
        next_tab_id: &mut usize,
        event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    ) {
        self.request_resume_at(tabs, active_tab, target, None, next_tab_id, event_tx);
    }

    /// [`RemoteSessionMode::request_resume`] that lands the new tab on entry
    /// `anchor`, for the conversation search to move to.
    pub(crate) fn request_resume_at(
        &self,
        tabs: &mut [Tab],
        active_tab: &mut usize,
        target: SessionResumeTarget,
        anchor: Option<EntryId>,
        next_tab_id: &mut usize,
        event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    ) {
        // A conversation is open in one tab at a time, as a second view of it
        // would only repeat the first.
        if let SessionResumeTarget::Id(id) = &target
            && let Some(position) = tabs
                .iter()
                .position(|tab| tab.is_remote_session(self.host.as_deref(), &id.to_string()))
        {
            select_tab(tabs, active_tab, position, None);
            return;
        }
        let requester = &mut tabs[*active_tab];
        requester.app.status = RESUME_LOADING_STATUS.to_owned();
        self.request_tab(
            RemoteTabTarget::Resume { target, anchor },
            requester,
            next_tab_id,
            event_tx,
        );
    }

    pub(crate) fn request_branch(
        &self,
        tab: &mut Tab,
        source_id: SessionId,
        point: BranchPoint,
        next_tab_id: &mut usize,
        event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    ) {
        if self.access.session_id().is_some() {
            tab.app.status = "Branching requires access to the Core host".to_owned();
            return;
        }
        tab.app.status = "Opening branch…".to_owned();
        self.request_tab(
            RemoteTabTarget::Branch(source_id, point),
            tab,
            next_tab_id,
            event_tx,
        );
    }
}

/// What startup does about project plugin trust before any tab loads plugins.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ProjectTrustDecision {
    Prompt,
    Trust,
    Skip,
}

/// Decide the startup trust action. The CLI flags and a non-interactive
/// terminal take precedence over `defaultProjectTrust`.
pub(crate) fn project_trust_decision(
    mode: preferences::ProjectTrustMode,
    interactive: bool,
    trust_project: bool,
    no_plugins: bool,
) -> ProjectTrustDecision {
    if no_plugins {
        return ProjectTrustDecision::Skip;
    }
    if trust_project {
        return ProjectTrustDecision::Trust;
    }
    if !interactive {
        return ProjectTrustDecision::Skip;
    }
    match mode {
        preferences::ProjectTrustMode::Ask => ProjectTrustDecision::Prompt,
        preferences::ProjectTrustMode::Always => ProjectTrustDecision::Trust,
        preferences::ProjectTrustMode::Never => ProjectTrustDecision::Skip,
    }
}

pub(crate) fn user_config_dir() -> Result<PathBuf> {
    vanora_core::runtime::resolve_agent_dir()
        .context("cannot locate the home directory for Vanora configuration")
}

pub(crate) struct RemoteSessionWorkerParams {
    pub(crate) tab_id: usize,
    pub(crate) session_id: String,
    pub(crate) history_anchor: Option<EntryId>,
    pub(crate) peer: RemotePeer,
    pub(crate) writer: RemoteSessionWriter,
    pub(crate) reader: RemoteSessionReader,
    pub(crate) prompt_rx: mpsc::UnboundedReceiver<TuiPrompt>,
    pub(crate) queue_rx: mpsc::UnboundedReceiver<QueuedInputRequest>,
    pub(crate) dequeue_rx: mpsc::UnboundedReceiver<()>,
    pub(crate) setting_rx: mpsc::UnboundedReceiver<SessionSettingRequest>,
    pub(crate) interaction_rx: mpsc::UnboundedReceiver<RemoteInteractionReply>,
    pub(crate) cancel_rx: tokio::sync::watch::Receiver<CancelCommand>,
    pub(crate) event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
    /// The Core runs on this machine, so this terminal's preferences, saved
    /// in the settings both read, also apply to the live conversation.
    pub(crate) local_core: bool,
    /// How to find the shared Core again after it restarted.
    pub(crate) shared_core: Option<SharedCoreReconnect>,
    /// How to open the conversation again in a restarted shared Core that
    /// never saw it saved.
    pub(crate) replacement: Option<ConversationReplacement>,
}

/// Where and how a tab's conversation was opened, so a shared Core that
/// restarted before the conversation's first message saved it can open a new
/// one in its place.
#[derive(Clone, Debug)]
pub(crate) struct ConversationReplacement {
    pub(crate) workspace: String,
    pub(crate) launch: Vec<String>,
    pub(crate) overrides: LaunchOverrides,
}

pub(crate) struct RemoteConnectionParams<'a> {
    pub(crate) tab_id: usize,
    pub(crate) session_id: &'a str,
    pub(crate) peer: &'a RemotePeer,
    pub(crate) local_core: bool,
    pub(crate) writer: RemoteSessionWriter,
    pub(crate) reader: RemoteSessionReader,
    pub(crate) prompt_rx: &'a mut mpsc::UnboundedReceiver<TuiPrompt>,
    pub(crate) setting_rx: &'a mut mpsc::UnboundedReceiver<SessionSettingRequest>,
    pub(crate) interaction_rx: &'a mut mpsc::UnboundedReceiver<RemoteInteractionReply>,
    pub(crate) cancel_rx: &'a mut tokio::sync::watch::Receiver<CancelCommand>,
    pub(crate) event_tx: &'a mpsc::UnboundedSender<(usize, UiEvent)>,
    pub(crate) active_prompt: &'a mut ActiveRemotePrompt,
    pub(crate) next_command_id: &'a mut u64,
    pub(crate) interactions_open: &'a mut bool,
    pub(crate) history_loaded_once: &'a mut bool,
    pub(crate) history_anchor: Option<EntryId>,
    pub(crate) abort_pending: &'a mut bool,
    pub(crate) pending_abort_id: &'a mut Option<String>,
    pub(crate) clear_queue_pending: &'a mut bool,
    pub(crate) pending_queue_clear_id: &'a mut Option<String>,
    pub(crate) queue_clear_reason: &'a mut QueueRestoreReason,
    pub(crate) queue_clear_uncertain: &'a mut bool,
    pub(crate) cancel_event_reported: &'a mut bool,
    pub(crate) ignored_prompt_settlements: &'a mut HashSet<String>,
    pub(crate) pending_settlements: &'a mut HashMap<String, PendingRemoteSettlement>,
    pub(crate) event_decoder: &'a mut crate::remote_events::RemoteEventDecoder,
    pub(crate) event_cursors: &'a mut HashMap<String, u64>,
    pub(crate) pending_settings: &'a mut HashMap<String, SessionSettingRequest>,
    pub(crate) tracked_queue_inputs: &'a mut Vec<QueuedInputRequest>,
    pub(crate) pending_agent_settings_refreshes: &'a mut HashSet<u64>,
    pub(crate) queue_rx: &'a mut mpsc::UnboundedReceiver<QueuedInputRequest>,
    pub(crate) dequeue_rx: &'a mut mpsc::UnboundedReceiver<()>,
    pub(crate) queue_channel_open: &'a mut bool,
    pub(crate) dequeue_channel_open: &'a mut bool,
    pub(crate) setting_channel_open: &'a mut bool,
    pub(crate) prompt_id_namespace: &'a str,
    pub(crate) side_questions: &'a mut SideQuestionsInFlight,
}

/// This tab's side questions the Core is answering, by the Core's question ID,
/// with the tab's own ID and the signal that stops their cancellation watch.
pub(crate) struct SideQuestionsInFlight {
    pub(crate) open: HashMap<String, (u64, tokio::sync::oneshot::Sender<()>)>,
    /// A question whose card closed, by the Core's ID, to stop on the Core.
    pub(crate) cancel_tx: mpsc::UnboundedSender<String>,
    pub(crate) cancel_rx: mpsc::UnboundedReceiver<String>,
}

impl SideQuestionsInFlight {
    pub(crate) fn new() -> Self {
        let (cancel_tx, cancel_rx) = mpsc::unbounded_channel();
        Self {
            open: HashMap::new(),
            cancel_tx,
            cancel_rx,
        }
    }

    /// Ask the Core a side question and stop it when its card closes.
    pub(crate) async fn ask(
        &mut self,
        writer: &mut RemoteSessionWriter,
        tab_id: usize,
        id: u64,
        question: String,
        cancellation: CancellationToken,
    ) -> Result<()> {
        let question_id = format!("t{tab_id}-btw-{id}");
        writer
            .send_side_question(&vanora_core::protocol::SideQuestionControlRequest::Ask {
                id: Some(question_id.clone()),
                question,
                question_id: Some(question_id.clone()),
            })
            .await?;
        let (done, finished) = tokio::sync::oneshot::channel();
        self.open.insert(question_id.clone(), (id, done));
        let cancel_tx = self.cancel_tx.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = cancellation.cancelled() => {
                    let _ = cancel_tx.send(question_id);
                }
                // The answer ended first; nothing is left to stop.
                _ = finished => {}
            }
        });
        Ok(())
    }

    /// Side-question records answer this tab's `/btw`, never the conversation:
    /// consume them, and hand back any other record.
    pub(crate) fn handle_record(
        &mut self,
        tab_id: usize,
        session_id: &str,
        record: RpcOutputRecord,
        event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    ) -> Option<RpcOutputRecord> {
        use vanora_core::protocol::{
            COMMAND_ASK_SIDE_QUESTION, COMMAND_CANCEL_SIDE_QUESTION, COMMAND_GET_SIDE_QUESTIONS,
            EVENT_SIDE_QUESTION_DELTA, EVENT_SIDE_QUESTION_END, EVENT_SIDE_QUESTION_START,
        };
        let send = |event: UiEvent| {
            let _ = event_tx.send((tab_id, event));
        };
        match record {
            RpcOutputRecord::Response(response)
                if response.command == COMMAND_GET_SIDE_QUESTIONS =>
            {
                if response.success {
                    let records = response
                        .data
                        .as_ref()
                        .and_then(|data| data["items"].as_array())
                        .into_iter()
                        .flatten()
                        .map(|item| vanora_core::runtime::SideQuestionRecord {
                            question: item["question"].as_str().unwrap_or_default().to_owned(),
                            answer: item["answer"].as_str().unwrap_or_default().to_owned(),
                            usage: item.get("usage").and_then(crate::remote_events::pi_usage),
                            recorded_at_ms: item["recordedAtMs"].as_u64().unwrap_or_default(),
                        })
                        .collect();
                    send(UiEvent::SideQuestionHistory {
                        session: Some(session_id.to_owned()),
                        records,
                    });
                }
                None
            }
            RpcOutputRecord::Response(response)
                if response.command == COMMAND_ASK_SIDE_QUESTION =>
            {
                if !response.success
                    && let Some((id, _)) = response
                        .id
                        .as_deref()
                        .and_then(|question_id| self.open.remove(question_id))
                {
                    send(UiEvent::SideQuestionFinished {
                        id,
                        result: Err(response
                            .error
                            .unwrap_or_else(|| "the Core could not ask the question".to_owned())),
                    });
                }
                None
            }
            RpcOutputRecord::Response(response)
                if response.command == COMMAND_CANCEL_SIDE_QUESTION =>
            {
                None
            }
            RpcOutputRecord::Event(event) => {
                let question_id = event["questionId"].as_str().unwrap_or_default();
                match event["type"].as_str() {
                    Some(EVENT_SIDE_QUESTION_START) => None,
                    Some(EVENT_SIDE_QUESTION_DELTA) => {
                        if let Some((id, _)) = self.open.get(question_id) {
                            send(UiEvent::SideQuestionText {
                                id: *id,
                                text: event["delta"].as_str().unwrap_or_default().to_owned(),
                            });
                        }
                        None
                    }
                    Some(EVENT_SIDE_QUESTION_END) => {
                        if let Some((id, _)) = self.open.remove(question_id) {
                            let result = if let Some(error) = event["error"].as_str() {
                                Err(error.to_owned())
                            } else if event["cancelled"].as_bool() == Some(true) {
                                Ok(None)
                            } else {
                                Ok(Some(vanora_core::runtime::SideAnswer {
                                    question: event["question"]
                                        .as_str()
                                        .unwrap_or_default()
                                        .to_owned(),
                                    text: event["answer"].as_str().unwrap_or_default().to_owned(),
                                    usage: event
                                        .get("usage")
                                        .and_then(crate::remote_events::pi_usage),
                                    provider: event["provider"]
                                        .as_str()
                                        .unwrap_or_default()
                                        .to_owned(),
                                    model: event["model"].as_str().unwrap_or_default().to_owned(),
                                }))
                            };
                            send(UiEvent::SideQuestionFinished { id, result });
                        }
                        None
                    }
                    _ => Some(RpcOutputRecord::Event(event)),
                }
            }
            record => Some(record),
        }
    }

    /// The connection closed, and the Core stopped every answer with it.
    pub(crate) fn connection_lost(
        &mut self,
        tab_id: usize,
        event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    ) {
        for (_, (id, _)) in self.open.drain() {
            let _ = event_tx.send((
                tab_id,
                UiEvent::SideQuestionFinished {
                    id,
                    result: Err("the connection to the Core was lost".to_owned()),
                },
            ));
        }
    }
}

/// The footer's model label while no provider is signed in, as Pi shows it.
pub(crate) const SIGNED_OUT_MODEL_LABEL: &str = vanora_core::runtime::SIGNED_OUT_MODEL_ID;

/// What a signed-out tab says when it opens and when it holds a prompt back.
pub(crate) const SIGNED_OUT_STATUS: &str =
    "Not signed in · run /login to sign in to a provider, or set a provider API key and restart";
