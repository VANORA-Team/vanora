//! Core's host-local contract for account-scoped shared circles.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::host_task::HostTaskStatus;

/// The trusted host controller applies consecutive revisions after verifying
/// circle membership with the deployment's authorization service. Empty sets unpublish a circle.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SharedCirclePublication {
    pub revision: u64,
    pub member_account_ids: BTreeSet<Uuid>,
    pub workspaces: Vec<SharedWorkspacePublication>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SharedWorkspacePublication {
    pub id: Uuid,
    pub name: String,
    pub path: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SharedCircleCredentialRequest {
    pub account_id: Uuid,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedCircleCredential {
    pub bearer_token: String,
    pub expires_at_ms: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedWorkspace {
    pub id: Uuid,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SharedCircleTaskRequest {
    pub prompt: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedCircleTask {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub prompt: String,
    pub status: HostTaskStatus,
    pub result: Option<String>,
}
