//! Access to workspaces on the authenticated Core host.

use crate::protocol::{
    SessionListItem,
    workspace::{HostWorkspace, WorkspacePathRequest, WorkspaceTrustStatus, WorkspaceTrustUpdate},
};
use anyhow::{Context, Result};

use crate::remote::{
    CreatedSessionResponse, RemotePeer, SessionListResponse, check_protocol_version,
};

impl RemotePeer {
    /// Browse an absolute path interpreted by Core, or the host's startup directory when omitted.
    pub async fn host_workspace(&self, path: Option<&str>) -> Result<HostWorkspace> {
        let mut url = self.endpoint(&["v2", "workspaces"])?;
        if let Some(path) = path {
            url.query_pairs_mut().append_pair("path", path);
        }
        self.get_json(self.http.get(url))
            .await
            .context("browse directories on the Vanora Core host")
    }

    /// Create a directory at an absolute path on the Core host, then browse it.
    pub async fn create_host_workspace(&self, path: &str) -> Result<HostWorkspace> {
        let url = self.endpoint(&["v2", "workspaces"])?;
        self.get_json(self.http.post(url).json(&WorkspacePathRequest {
            path: path.to_owned(),
        }))
        .await
        .context("create directory on the Vanora Core host")
    }

    /// Look up the effective working directory of a live or saved session.
    pub async fn session_workspace(&self, id: &str) -> Result<WorkspaceTrustStatus> {
        let url = self.endpoint(&["v2", "sessions", id, "workspace"])?;
        self.get_json(self.http.get(url))
            .await
            .context("read the remote session workspace")
    }

    /// Read the persisted trust decision for a workspace on this host.
    pub async fn host_workspace_trust(&self, path: &str) -> Result<WorkspaceTrustStatus> {
        let mut url = self.endpoint(&["v2", "workspaces", "trust"])?;
        url.query_pairs_mut().append_pair("path", path);
        self.get_json(self.http.get(url))
            .await
            .context("read workspace trust on the Vanora Core host")
    }

    /// Save a trust decision for the canonical path shown during review.
    pub async fn set_host_workspace_trust(
        &self,
        path: &str,
        trusted: bool,
    ) -> Result<WorkspaceTrustStatus> {
        let url = self.endpoint(&["v2", "workspaces", "trust"])?;
        self.get_json(self.http.put(url).json(&WorkspaceTrustUpdate {
            path: path.to_owned(),
            trusted,
        }))
        .await
        .context("save workspace trust on the Vanora Core host")
    }

    /// List saved sessions belonging to the specified host work directory.
    pub async fn list_workspace_sessions(&self, path: &str) -> Result<Vec<SessionListItem>> {
        let mut url = self.endpoint(&["v2", "workspaces", "sessions"])?;
        url.query_pairs_mut().append_pair("path", path);
        let response: SessionListResponse = self
            .get_json(self.http.get(url))
            .await
            .context("list remote workspace sessions")?;
        check_protocol_version(response.protocol_version)?;
        response
            .session_summaries
            .context("missing workspace session summaries")
    }

    /// Create a new session with its tools and project resources bound to the given directory.
    pub async fn create_workspace_session(&self, path: &str) -> Result<String> {
        self.create_workspace_session_with_launch(path, &[]).await
    }

    /// Open a conversation in `path` configured by `launch`, the `vanora
    /// serve` options a terminal would otherwise start a Core of its own with.
    pub async fn create_workspace_session_with_launch(
        &self,
        path: &str,
        launch: &[String],
    ) -> Result<String> {
        let url = self.endpoint(&["v2", "workspaces", "sessions"])?;
        let response: CreatedSessionResponse = self
            .get_json(self.http.post(url).json(
                &crate::protocol::workspace::WorkspaceSessionRequest {
                    path: path.to_owned(),
                    launch: launch.to_vec(),
                    resume: None,
                },
            ))
            .await
            .context("create remote workspace session")?;
        response.into_session_id()
    }

    /// Open the saved conversation `session_id` in `path` rather than the
    /// folder it recorded. One a client already has open keeps its folder.
    pub async fn reopen_session_in(&self, session_id: &str, path: &str) -> Result<String> {
        let url = self.endpoint(&["v2", "workspaces", "sessions"])?;
        let response: CreatedSessionResponse = self
            .get_json(self.http.post(url).json(
                &crate::protocol::workspace::WorkspaceSessionRequest {
                    path: path.to_owned(),
                    launch: Vec::new(),
                    resume: Some(session_id.to_owned()),
                },
            ))
            .await
            .context("reopen the conversation in another folder")?;
        response.into_session_id()
    }
}
