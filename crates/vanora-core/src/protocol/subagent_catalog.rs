//! Authoritative subagent role catalog returned by HTTP and session RPC.

use serde::{Deserialize, Serialize};

/// One model identity resolved by Core for a subagent role.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedSubagentModelInfo {
    pub provider: String,
    pub model_id: String,
}

/// One discoverable subagent role and the model Core will use for a normal launch.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentRoleInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Where the winning definition came from: `builtin`, `user`, `project` or `plugin`.
    pub origin: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_detail: Option<String>,
    /// `available`, `needs_confirmation`, `unavailable` or `unknown`.
    pub availability: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub selectable: bool,
    pub editable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_configured_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_model: Option<String>,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_model: Option<ResolvedSubagentModelInfo>,
    pub effective_source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation: Option<String>,
}

/// The complete role catalog for a workspace or a live session.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentsCatalog {
    pub workspace_trusted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global_model: Option<String>,
    pub global_source: String,
    #[serde(default)]
    pub roles: Vec<SubagentRoleInfo>,
    /// Revision of the catalog inputs; clients may discard stale responses.
    pub revision: String,
}
