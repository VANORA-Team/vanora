//! APIs for submitting, monitoring, and returning delegated work.

use anyhow::{Context, Result};
use vanora_protocol::host_task::{
    HostTaskCompletion, HostTaskFileChange, HostTaskObservation, HostTaskRecord, HostTaskRequest,
    HostTaskVersion,
};

use crate::{RemoteServerClient, RemoteServerHttpError};

impl RemoteServerClient {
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
        self.send_host_task_request(self.http.post(url).json(completion))
            .await?;
        Ok(())
    }

    async fn host_task_json<T: serde::de::DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<T> {
        let response = self.send_host_task_request(request).await?;
        crate::read_json_with_limit(response, crate::MAX_JSON_RESPONSE_BYTES)
            .await
            .context("decode Host task response")
    }

    async fn send_host_task_request(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response> {
        let mut response = request
            .bearer_auth(&self.bearer_token)
            .send()
            .await
            .context("send authenticated request to Vanora Core")?;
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
