//! OAuth credentials for the configured shared-circle authority.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use reqwest::{Method, Url};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    client::RemoteServerClient,
    protocol::shared_circle::{CircleTaskRequest, SharedCircleTask, SharedWorkspace},
};

use super::{OFFICIAL_RELAY_URL, service_url};

#[derive(Clone)]
pub(crate) struct CircleAuthority {
    relay: Url,
    token_file: Option<PathBuf>,
}

impl CircleAuthority {
    pub(crate) fn new(relay: Option<&str>, token_file: Option<PathBuf>) -> Result<Self> {
        let relay = service_url(relay.unwrap_or(OFFICIAL_RELAY_URL))?;
        ensure!(
            token_file.is_some() || relay == service_url(OFFICIAL_RELAY_URL)?,
            "a custom shared-circle Relay requires an OAuth access-token file"
        );
        let token_file = token_file.map(std::path::absolute).transpose()?;
        Ok(Self { relay, token_file })
    }

    pub(crate) fn relay(&self) -> &Url {
        &self.relay
    }

    pub(crate) fn token_file(&self) -> Option<&Path> {
        self.token_file.as_deref()
    }

    pub(crate) fn http_url(&self) -> Url {
        let mut url = self.relay.clone();
        let scheme = if url.scheme() == "wss" {
            "https"
        } else {
            "http"
        };
        url.set_scheme(scheme).expect("Relay URL permits HTTP");
        url
    }

    pub(crate) async fn access_token(&self) -> Result<String> {
        let Some(path) = &self.token_file else {
            return crate::runtime::resolve_vanora_relay_token().await;
        };
        let value = tokio::fs::read_to_string(path)
            .await
            .with_context(|| format!("read device circle access token from {}", path.display()))?;
        let token = value.trim();
        ensure!(
            !token.is_empty()
                && token.len() <= 16 * 1024
                && token.bytes().all(|byte| byte.is_ascii_graphic()),
            "invalid device circle access token"
        );
        Ok(token.to_owned())
    }

    pub(crate) async fn connect(&self) -> Result<CircleClient> {
        let token = self.access_token().await?;
        Ok(CircleClient {
            relay: RemoteServerClient::new(self.http_url().as_str(), &token)?,
            relay_url: self.relay.to_string(),
            token,
        })
    }
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CircleSummary {
    pub id: Uuid,
    pub name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CircleList {
    pub account_id: Uuid,
    pub username: Option<String>,
    pub circles: Vec<CircleSummary>,
    #[serde(default = "invitations_enabled")]
    pub invitations_enabled: bool,
}

fn invitations_enabled() -> bool {
    true
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CircleMember {
    pub account_id: Uuid,
    pub username: Option<String>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CircleDevice {
    pub host_id: String,
    pub name: String,
    pub owner_account_id: Uuid,
    pub online: bool,
    pub workspace_ids: Option<Vec<Uuid>>,
}

pub(crate) struct CircleEvents {
    response: reqwest::Response,
    pending: Vec<u8>,
}

impl CircleEvents {
    pub(crate) async fn next(&mut self) -> Result<bool> {
        const MAX_FRAME: usize = 64 * 1024;
        loop {
            if let Some(end) = self.pending.windows(2).position(|bytes| bytes == b"\n\n") {
                ensure!(end <= MAX_FRAME, "Circle event is too large");
                let recognized = self.pending[..end]
                    .split(|byte| *byte == b'\n')
                    .any(|line| {
                        matches!(
                            line,
                            b"event: snapshot"
                                | b"event: device_online"
                                | b"event: device_offline"
                                | b"event: publication_changed"
                        )
                    });
                drop(self.pending.drain(..end + 2));
                if recognized {
                    return Ok(true);
                }
                continue;
            }
            ensure!(self.pending.len() <= MAX_FRAME, "Circle event is too large");
            let chunk = tokio::time::timeout(Duration::from_secs(40), self.response.chunk())
                .await
                .context("Circle event stream stopped responding")??;
            let Some(chunk) = chunk else {
                return Ok(false);
            };
            self.pending.extend_from_slice(&chunk);
        }
    }
}

pub(crate) async fn relay_workspace_settings(
    core: &RemoteServerClient,
    workspaces: Option<Value>,
) -> Result<Value> {
    let method = if workspaces.is_some() {
        Method::PUT
    } else {
        Method::GET
    };
    core.shared_circle_request(method, &["v2", "relay-workspaces"], workspaces)
        .await
}

pub(crate) struct CircleClient {
    relay: RemoteServerClient,
    relay_url: String,
    token: String,
}

impl CircleClient {
    pub(crate) async fn request(
        &self,
        method: Method,
        path: &[&str],
        body: Option<Value>,
    ) -> Result<Value> {
        self.relay.shared_circle_request(method, path, body).await
    }

    pub(crate) async fn list(&self) -> Result<CircleList> {
        let value = self.request(Method::GET, &["circles"], None).await?;
        let mut list: CircleList = serde_json::from_value(value)?;
        if list.username.is_none() {
            list.username = self.oauth_username();
        }
        Ok(list)
    }

    pub(crate) fn oauth_username(&self) -> Option<String> {
        crate::runtime::jwt_claim_string(&self.token, ["preferred_username"])
            .map(|name| name.trim().to_owned())
            .filter(|name| {
                !name.is_empty() && name.len() <= 512 && !name.chars().any(char::is_control)
            })
    }

    pub(crate) async fn invite(&self, circle: Uuid, account: Option<Uuid>) -> Result<Value> {
        self.request(
            Method::POST,
            &["circles", &circle.to_string(), "invitations"],
            account.map(|id| json!({ "accountId": id })),
        )
        .await
    }

    pub(crate) async fn members(&self, circle: Uuid) -> Result<Vec<CircleMember>> {
        let value = self
            .request(
                Method::GET,
                &["circles", &circle.to_string(), "members"],
                None,
            )
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    async fn discover_token(&self, circle: &str) -> Result<String> {
        let ticket = self
            .request(
                Method::POST,
                &["circles", circle, "tickets"],
                Some(json!({"kind":"discover"})),
            )
            .await?;
        Ok(ticket["bearerToken"]
            .as_str()
            .context("Relay did not return a discovery ticket")?
            .to_owned())
    }

    pub(crate) async fn events(&self, circle: Uuid) -> Result<CircleEvents> {
        let bearer = self.discover_token(&circle.to_string()).await?;
        let relay = self.relay.with_bearer_token(&bearer)?;
        let response =
            tokio::time::timeout(Duration::from_secs(15), relay.circle_event_response(circle))
                .await??;
        Ok(CircleEvents {
            response,
            pending: Vec::new(),
        })
    }

    pub(crate) async fn has_inherited_devices(&self, circle: Uuid) -> Result<bool> {
        let devices = self
            .request(
                Method::GET,
                &["circles", &circle.to_string(), "devices"],
                None,
            )
            .await?;
        let devices = devices
            .as_array()
            .context("Relay did not return a device list")?;
        Ok(devices
            .iter()
            .any(|device| device["workspaceIds"].is_null()))
    }

    pub(crate) async fn devices(&self, circle: Uuid) -> Result<Value> {
        let circle = circle.to_string();
        let devices_path = ["circles", &circle, "devices"];
        let (mut devices, bearer) = tokio::try_join!(
            self.request(Method::GET, &devices_path, None),
            self.discover_token(&circle),
        )?;
        let online = self
            .relay
            .with_bearer_token(&bearer)?
            .shared_circle_request(Method::GET, &["peers"], None)
            .await?;
        let online: BTreeSet<_> = online["peers"]
            .as_array()
            .context("invalid Relay peer list")?
            .iter()
            .filter_map(|peer| peer["hostId"].as_str())
            .collect();
        for device in devices
            .as_array_mut()
            .context("invalid Relay device list")?
        {
            let id = device["hostId"].as_str().context("device has no host ID")?;
            device["online"] = json!(online.contains(id));
        }
        Ok(devices)
    }

    pub(crate) async fn publish(
        &self,
        core: &RemoteServerClient,
        circle: Uuid,
        name: &str,
        workspaces: Value,
        sync: Option<&CircleAuthority>,
    ) -> Result<Value> {
        let mut body = json!({
            "relayUrl": self.relay_url, "accessToken": self.token, "name": name,
            "workspaces": workspaces,
        });
        if let Some(sync) = sync {
            body["automaticSync"] = json!({ "tokenFile": sync.token_file() });
        }
        core.shared_circle_request(
            Method::PUT,
            &["v2", "shared-circle-relay", &circle.to_string()],
            Some(body),
        )
        .await
    }

    pub(crate) async fn device_request(
        &self,
        core: &RemoteServerClient,
        circle: Uuid,
        host_id: &str,
        operation: &CircleTaskRequest,
    ) -> Result<Value> {
        core.shared_circle_request(
            Method::POST,
            &["v2", "shared-circle-relay", &circle.to_string(), "request"],
            Some(json!({
                "relayUrl": self.relay_url, "accessToken": self.token,
                "hostId": host_id, "operation": operation,
            })),
        )
        .await
    }

    pub(crate) async fn device_details(
        &self,
        core: &RemoteServerClient,
        circle: Uuid,
        host: &str,
    ) -> Result<(Vec<SharedWorkspace>, Vec<SharedCircleTask>)> {
        // The Relay opens a separate short-lived tunnel for each operation.
        let workspaces = self
            .device_request(core, circle, host, &CircleTaskRequest::Workspaces)
            .await?;
        let tasks = self
            .device_request(core, circle, host, &CircleTaskRequest::Tasks)
            .await?;
        Ok((
            serde_json::from_value(workspaces)?,
            serde_json::from_value(tasks)?,
        ))
    }
}
