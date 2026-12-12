//! APIs for submitting, monitoring, and returning delegated work.

use std::time::Duration;

use crate::protocol::{
    host_task::{
        HostTaskCodeProbe, HostTaskCompletion, HostTaskFileChange, HostTaskObservation,
        HostTaskRecord, HostTaskRequest, HostTaskVersion,
    },
    workspace::{HostTaskDirectoryPage, HostWorkspaceDirectory},
};
use anyhow::{Context, Result, ensure};

use crate::client::{RemoteServerClient, RemoteServerHttpError};

const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_PROBE_RESPONSE_BYTES: usize = 32 * 1024;
const MAX_DIRECTORY_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

impl RemoteServerClient {
    /// Bind an approval to a stable destination and any explicit grant.
    pub fn host_task_destination_binding(&self) -> String {
        use ring::digest::{Context, SHA256};

        let mut digest = Context::new(&SHA256);
        digest.update(b"vanora-host-dispatch-receipt-v1\0");
        let destination = if let Some(device) = &self.device {
            digest.update(b"device\0");
            device.host_id.as_str()
        } else {
            self.relay
                .as_ref()
                .map_or(self.base_url.as_str(), |relay| relay.binding.as_str())
        };
        digest.update(destination.as_bytes());
        digest.update(b"\0");
        if let Some(token) = &self.bearer_token {
            digest.update(token.as_bytes());
        }
        data_encoding::HEXLOWER.encode(digest.finish().as_ref())
    }

    pub async fn host_task_directory_roots(&self) -> Result<Vec<HostWorkspaceDirectory>> {
        let url = self.endpoint(&["v2", "host-task-directories", "roots"])?;
        self.host_task_bounded_json(
            self.http.get(url).timeout(DISCOVERY_TIMEOUT),
            MAX_DIRECTORY_RESPONSE_BYTES,
        )
        .await
        .context("list Host task directory roots")
    }

    /// Browse directories without opening a Vanora session.
    pub async fn host_task_directory(
        &self,
        path: &str,
        after: Option<&str>,
    ) -> Result<HostTaskDirectoryPage> {
        let mut url = self.endpoint(&["v2", "host-task-directories"])?;
        url.query_pairs_mut().append_pair("path", path);
        if let Some(after) = after {
            url.query_pairs_mut().append_pair("after", after);
        }
        self.host_task_bounded_json(
            self.http.get(url).timeout(DISCOVERY_TIMEOUT),
            MAX_DIRECTORY_RESPONSE_BYTES,
        )
        .await
        .context("browse directories for the Host task")
    }

    pub async fn host_task_destination_code(&self, path: &str) -> Result<HostTaskCodeProbe> {
        let mut url = self.endpoint(&["v2", "host-task-code"])?;
        url.query_pairs_mut().append_pair("path", path);
        self.host_task_bounded_json(
            self.http.get(url).timeout(DISCOVERY_TIMEOUT),
            MAX_PROBE_RESPONSE_BYTES,
        )
        .await
        .context("inspect code in the selected Host directory")
    }

    pub async fn host_task_source_code(&self, session: &str) -> Result<HostTaskCodeProbe> {
        let url = self.endpoint(&["v2", "sessions", session, "host-task-code"])?;
        self.host_task_bounded_json(
            self.http.get(url).timeout(DISCOVERY_TIMEOUT),
            MAX_PROBE_RESPONSE_BYTES,
        )
        .await
        .context("inspect code in the source session directory")
    }

    pub async fn host_tasks(&self, source_session_id: Option<&str>) -> Result<Vec<HostTaskRecord>> {
        let mut url = self.endpoint(&["v2", "host-tasks"])?;
        if let Some(id) = source_session_id {
            url.query_pairs_mut().append_pair("sourceSessionId", id);
        }
        self.host_task_json(self.http.get(url))
            .await
            .context("list Host tasks")
    }

    pub async fn host_task(&self, id: &str) -> Result<HostTaskRecord> {
        Ok(self.observe_host_task(id).await?.record)
    }

    /// Read a task and its pending requests without opening its session.
    pub async fn observe_host_task(&self, id: &str) -> Result<HostTaskObservation> {
        let url = self.endpoint(&["v2", "host-tasks", id])?;
        self.host_task_json(self.http.get(url))
            .await
            .context("read Host task")
    }

    pub async fn host_task_submit(
        &self,
        id: &str,
        request: &HostTaskRequest,
    ) -> Result<HostTaskRecord> {
        ensure!(
            request.execution.is_none() || !request.has_legacy_inputs(),
            "a Host task execution choice cannot carry legacy workspace or version fields"
        );
        let url = self.endpoint(&["v2", "host-tasks", id])?;
        self.host_task_json(self.http.put(url).json(request))
            .await
            .context("submit Host task")
    }

    pub async fn cancel_host_task(&self, id: &str) -> Result<HostTaskRecord> {
        let url = self.endpoint(&["v2", "host-tasks", id])?;
        self.host_task_json(self.http.delete(url))
            .await
            .context("cancel Host task")
    }

    pub async fn host_task_changes(&self, id: &str) -> Result<Vec<HostTaskFileChange>> {
        let url = self.endpoint(&["v2", "host-tasks", id, "changes"])?;
        self.host_task_json(self.http.get(url))
            .await
            .context("retrieve Host task changes")
    }

    pub async fn host_task_source_version(&self, session_id: &str) -> Result<HostTaskVersion> {
        let url = self.endpoint(&["v2", "sessions", session_id, "host-task-version"])?;
        self.host_task_json(self.http.get(url))
            .await
            .context("verify the source workspace files")
    }

    pub async fn host_task_destination_version(&self, workspace: &str) -> Result<HostTaskVersion> {
        let mut url = self.endpoint(&["v2", "host-task-version"])?;
        url.query_pairs_mut().append_pair("workspace", workspace);
        self.host_task_json(self.http.get(url))
            .await
            .context("verify the destination workspace files")
    }

    pub async fn retain_host_task_origin(&self, session_id: &str) -> Result<()> {
        let url = self.endpoint(&["v2", "sessions", session_id, "host-task-origin"])?;
        self.send_request(self.http.post(url))
            .await
            .context("save Host task source session")?;
        Ok(())
    }

    pub async fn publish_host_task_completion(
        &self,
        session_id: &str,
        completion: &HostTaskCompletion,
    ) -> Result<()> {
        let url = self.endpoint(&["v2", "sessions", session_id, "host-task-result"])?;
        self.request_with(
            self.http.post(url).json(completion),
            Self::check_host_task_response,
        )
        .await?;
        Ok(())
    }

    async fn host_task_bounded_json<T: serde::de::DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
        limit: usize,
    ) -> Result<T> {
        self.request_with(request, |response| async move {
            let response = Self::check_host_task_response(response).await?;
            Self::read_discovery_response(response, limit).await
        })
        .await
    }

    async fn read_discovery_response<T: serde::de::DeserializeOwned>(
        mut response: reqwest::Response,
        limit: usize,
    ) -> Result<T> {
        ensure!(
            response
                .content_length()
                .is_none_or(|length| length <= limit as u64),
            "Host discovery response exceeds its size limit"
        );
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .context("read Host discovery response")?
        {
            ensure!(
                chunk.len() <= limit - body.len(),
                "Host discovery response exceeds its size limit"
            );
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body).context("decode Host discovery response")
    }

    async fn host_task_json<T: serde::de::DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<T> {
        self.request_with(request, async |response| {
            let response = Self::check_host_task_response(response).await?;
            crate::client::read_json_with_limit(response, crate::client::MAX_JSON_RESPONSE_BYTES)
                .await
                .context("decode Host task response")
        })
        .await
    }

    async fn check_host_task_response(
        mut response: reqwest::Response,
    ) -> Result<reqwest::Response> {
        if response.status().is_success() {
            return Ok(response);
        }
        let error: anyhow::Error =
            RemoteServerHttpError::from_response(response.status(), response.headers(), None)
                .into();
        let mut body = Vec::new();
        while let Ok(Some(chunk)) = response.chunk().await {
            if chunk.len() > 8192_usize.saturating_sub(body.len()) {
                return Err(error);
            }
            body.extend_from_slice(&chunk);
        }
        if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&body)
            && let Some(message) = json
                .pointer("/error/message")
                .and_then(serde_json::Value::as_str)
        {
            return Err(error.context(message.to_owned()));
        }
        Err(error)
    }
}
