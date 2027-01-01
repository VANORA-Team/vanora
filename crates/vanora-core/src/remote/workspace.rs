//! Access to workspaces on the authenticated Core host.

use crate::protocol::{
    SessionListItem,
    workspace::{
        HostWorkspace, WorkspacePathRequest, WorkspaceSessionRequest, WorkspaceTrustStatus,
        WorkspaceTrustUpdate,
    },
};
use anyhow::{Context, Result};

use crate::remote::{
    CreatedSessionResponse, MAX_JSON_RESPONSE_BYTES, RemotePeer, SessionListResponse,
    check_protocol_version, read_json_with_limit,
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
        self.open_workspace_session(&WorkspaceSessionRequest {
            path: path.to_owned(),
            launch: launch.to_vec(),
            resume: None,
        })
        .await
        .context("create remote workspace session")
    }

    /// Open the saved conversation `session_id` in `path` rather than the
    /// folder it recorded. One a client already has open keeps its folder.
    pub async fn reopen_session_in(&self, session_id: &str, path: &str) -> Result<String> {
        self.open_workspace_session(&WorkspaceSessionRequest {
            path: path.to_owned(),
            launch: Vec::new(),
            resume: Some(session_id.to_owned()),
        })
        .await
        .context("reopen the conversation in another folder")
    }

    async fn open_workspace_session(&self, request: &WorkspaceSessionRequest) -> Result<String> {
        let url = self.endpoint(&["v2", "workspaces", "sessions"])?;
        let response: CreatedSessionResponse = self
            .request_with(self.http.post(url).json(request), async |response| {
                let response = Self::check_response_with_reason(response).await?;
                read_json_with_limit(response, MAX_JSON_RESPONSE_BYTES).await
            })
            .await?;
        response.into_session_id()
    }

    /// List the Projects of the Core's host.
    pub async fn list_projects(&self) -> Result<Vec<crate::protocol::projects::Project>> {
        let url = self.endpoint(&["v2", "projects"])?;
        #[derive(serde::Deserialize)]
        struct Projects {
            projects: Vec<crate::protocol::projects::Project>,
        }
        let projects: Projects = self
            .get_json(self.http.get(url))
            .await
            .context("list projects on the Vanora Core host")?;
        Ok(projects.projects)
    }

    /// Create a Project on the Core's host. Owner only.
    pub async fn create_project(
        &self,
        edit: &crate::protocol::projects::ProjectEdit,
    ) -> Result<crate::protocol::projects::Project> {
        let url = self.endpoint(&["v2", "projects"])?;
        #[derive(serde::Deserialize)]
        struct Created {
            projects: Vec<crate::protocol::projects::Project>,
        }
        let created: Created = self
            .get_json(self.http.post(url).json(edit))
            .await
            .context("create a project on the Vanora Core host")?;
        created
            .projects
            .into_iter()
            .next()
            .context("the Core returned no project")
    }

    /// Update a Project's name, directories, or variables. Owner only. A
    /// masked variable value keeps the stored secret.
    pub async fn update_project(
        &self,
        id: &str,
        edit: &crate::protocol::projects::ProjectEdit,
    ) -> Result<crate::protocol::projects::Project> {
        let url = self.endpoint(&["v2", "projects", id])?;
        #[derive(serde::Deserialize)]
        struct Updated {
            projects: Vec<crate::protocol::projects::Project>,
        }
        let updated: Updated = self
            .get_json(self.http.patch(url).json(edit))
            .await
            .context("update the project on the Vanora Core host")?;
        updated
            .projects
            .into_iter()
            .next()
            .context("the Core returned no project")
    }

    /// Delete a Project. Its directories, files and sessions stay.
    pub async fn delete_project(&self, id: &str) -> Result<()> {
        let url = self.endpoint(&["v2", "projects", id])?;
        self.send_request(self.http.delete(url))
            .await
            .context("delete the project on the Vanora Core host")?;
        Ok(())
    }

    /// Read the trust status of every directory of a Project.
    pub async fn project_trust(
        &self,
        id: &str,
    ) -> Result<Vec<crate::protocol::projects::ProjectDirectoryStatus>> {
        let url = self.endpoint(&["v2", "projects", id, "trust"])?;
        self.get_json(self.http.get(url))
            .await
            .context("read project trust on the Vanora Core host")
    }

    /// Open a conversation in one directory of a Project. The session's file
    /// tools and shell reach the Project's other directories, and its shell
    /// commands start with the Project's environment.
    pub async fn create_project_session(
        &self,
        project_id: &str,
        directory: &str,
    ) -> Result<String> {
        let url = self.endpoint(&["v2", "projects", project_id, "sessions"])?;
        let response: CreatedSessionResponse = self
            .request_with(
                self.http
                    .post(url)
                    .json(&crate::protocol::projects::ProjectSessionRequest {
                        directory: directory.to_owned(),
                        launch: Vec::new(),
                        request_id: None,
                    }),
                async |response| {
                    let response = Self::check_response_with_reason(response).await?;
                    read_json_with_limit(response, MAX_JSON_RESPONSE_BYTES).await
                },
            )
            .await?;
        response.into_session_id()
    }
}
