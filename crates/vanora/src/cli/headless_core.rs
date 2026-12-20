//! The private Core a headless run executes its conversation in.
//!
//! `vanora -p`, `--mode json`, `--mode rpc`, `--mode acp` and `--mode mcp`
//! build their conversation from their own options, as they always have, and
//! hand it to a Core inside their own process. They then drive it as a Core
//! client, the way the terminal UI does, so every conversation runs on the
//! Core's execution path. Like the terminal UI's `--no-daemon` Core, it
//! listens only on a loopback port with an owner token that never leaves the
//! process, keeps its Core state in a directory of its own, and stops with
//! the run. Unlike the shared Core, it uses the run's own environment and
//! leaves nothing running afterwards.

use std::{net::SocketAddr, sync::Arc};

use anyhow::{Context, Result};

use crate::remote::{RemotePeer, RemoteSessionReader, RemoteSessionWriter};
use crate::runtime::{
    AgentSession, PromptTemplates, RunConfig, SessionDefaults, SessionId, SessionStore,
    SkillCatalog, plugins::PluginManager, workspace_resources::WorkspaceResourceOptions,
};

/// What a headless Core configures the conversations it creates with: the
/// same resources the run configured its own conversation with, so a
/// conversation the client opens later (`new_session`, a fork) matches it.
pub(crate) struct HeadlessResources {
    pub(crate) store: SessionStore,
    pub(crate) config: RunConfig,
    pub(crate) templates: Arc<PromptTemplates>,
    pub(crate) skills: Arc<SkillCatalog>,
    pub(crate) plugins: Arc<PluginManager>,
    pub(crate) resource_options: WorkspaceResourceOptions,
    pub(crate) session_defaults: SessionDefaults,
}

/// The state of a private Core: its request ledger and grants, which the
/// shared Core and every other private Core keep apart, since each owns its
/// own. It lives in the user's Vanora directory, named after the process that
/// owns it, and goes away with the Core. One a killed process left behind is
/// removed by the next private Core that starts.
pub(crate) struct PrivateCoreState {
    path: std::path::PathBuf,
}

impl PrivateCoreState {
    pub(crate) fn create() -> Result<Self> {
        let parent = crate::runtime::resolve_agent_dir()?
            .join("run")
            .join("private-cores");
        std::fs::create_dir_all(&parent)
            .with_context(|| format!("create {}", parent.display()))?;
        let own = std::process::id();
        for entry in std::fs::read_dir(&parent).into_iter().flatten().flatten() {
            let owner = entry
                .file_name()
                .to_str()
                .and_then(|name| name.split('-').next()?.parse::<u32>().ok());
            if owner.is_some_and(|pid| {
                pid != own && !crate::runtime::daemon::endpoint_is_live(pid)
            }) {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
        let path = parent.join(format!("{own}-{}", SessionId::new()));
        // It holds bearer grants.
        #[cfg(unix)]
        let directory = {
            let mut directory = std::fs::DirBuilder::new();
            std::os::unix::fs::DirBuilderExt::mode(&mut directory, 0o700);
            directory
        };
        #[cfg(not(unix))]
        let directory = std::fs::DirBuilder::new();
        directory
            .create(&path)
            .with_context(|| format!("create the private Core state {}", path.display()))?;
        Ok(Self { path })
    }

    pub(crate) fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for PrivateCoreState {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// A Core serving one headless run's conversations.
pub(crate) struct HeadlessCore {
    peer: RemotePeer,
    session_id: String,
    sessions: crate::server::SessionManager,
    stop: tokio::sync::oneshot::Sender<()>,
    stopped: tokio::task::JoinHandle<Result<()>>,
}

impl HeadlessCore {
    /// Start a Core that serves `agent`, the conversation the run built.
    ///
    /// `frontend` says how the run answers the conversation: without an
    /// interactive one, its approvals and questions fail closed, as they do
    /// when nobody can answer them.
    pub(crate) async fn start(
        resources: HeadlessResources,
        agent: AgentSession,
        frontend: crate::server::SessionFrontend,
    ) -> Result<Self> {
        // The Core keeps its grants and request ledger here, apart from the
        // shared Core's and every other run's, so they all run side by side
        // over the same saved conversations.
        let state = PrivateCoreState::create()?;
        let sessions = crate::server::SessionManager::with_prompt_resources_at(
            resources.store,
            state.path().to_path_buf(),
            resources.config,
            resources.templates,
            resources.skills,
        )
        .with_plugins(resources.plugins)
        .with_workspace_resource_options(resources.resource_options)
        .with_session_defaults(resources.session_defaults);
        let session_id = sessions
            .register_session(agent, frontend)?
            .session_id()
            .to_string();
        let registry = sessions.clone();
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .context("bind the headless Core to a loopback port")?;
        let address = listener
            .local_addr()
            .context("read the headless Core address")?;
        let owner_token = SessionId::new().to_string();
        let grants_database = crate::runtime::storage::state_path(state.path());
        let (stop, stop_requested) = tokio::sync::oneshot::channel::<()>();
        let token = owner_token.clone();
        let stopped = tokio::spawn(async move {
            // The state directory lives as long as the Core that uses it.
            let _state = state;
            crate::server::serve_inner(
                listener,
                sessions,
                None,
                token,
                grants_database,
                crate::server::ServeOptions {
                    shutdown: Some(Box::pin(async move {
                        // A dropped sender stops the Core as well, so a run
                        // that ends early never leaves it serving.
                        let _ = stop_requested.await;
                    })),
                    ..crate::server::ServeOptions::default()
                },
            )
            .await
        });
        // A run reports the agent's warnings and edit previews, as it did when
        // the conversation ran in its own process.
        let peer = RemotePeer::new(&format!("http://{address}"), owner_token)
            .context("configure the headless Core client")?
            .with_vanora_extensions();
        Ok(Self {
            peer,
            session_id,
            sessions: registry,
            stop,
            stopped,
        })
    }

    /// Serve another conversation the run built, such as the one an RPC
    /// client switches to, and return the ID it is addressed by here.
    pub(crate) fn register(
        &self,
        agent: AgentSession,
        frontend: crate::server::SessionFrontend,
    ) -> Result<String> {
        Ok(self
            .sessions
            .register_session(agent, frontend)?
            .session_id()
            .to_string())
    }

    /// Stop serving a conversation the run no longer uses.
    pub(crate) async fn close(&self, session_id: &str) -> Result<()> {
        self.sessions
            .close_session(session_id.parse().context("parse a headless session ID")?)
            .await;
        Ok(())
    }

    /// The client of this Core, with owner access.
    pub(crate) fn peer(&self) -> &RemotePeer {
        &self.peer
    }

    /// The ID the run's own conversation is addressed by in this Core. An
    /// unsaved conversation has one here too, though it reports none.
    pub(crate) fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Open a stream to the run's own conversation.
    pub(crate) async fn connect(&self) -> Result<(RemoteSessionWriter, RemoteSessionReader)> {
        self.connect_to(&self.session_id).await
    }

    /// Open a stream to a conversation this Core serves.
    pub(crate) async fn connect_to(
        &self,
        session_id: &str,
    ) -> Result<(RemoteSessionWriter, RemoteSessionReader)> {
        Ok(self
            .peer
            .connect_session(session_id)
            .await
            .context("connect to the headless Core")?
            .into_parts())
    }

    /// Stop the Core and wait for it. Stopping ends the conversation's
    /// worker, which shuts down its plugins.
    pub(crate) async fn stop(self) -> Result<()> {
        let _ = self.stop.send(());
        self.stopped
            .await
            .context("the headless Core stopped unexpectedly")?
    }
}
