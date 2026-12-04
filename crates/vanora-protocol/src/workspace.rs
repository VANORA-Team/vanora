//! Directory selection on the Core host.

use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostWorkspace {
    pub path: String,
    pub parent: Option<String>,
    pub directories: Vec<HostWorkspaceDirectory>,
    pub trusted: Option<bool>,
}

/// One page of the directory-only Host dispatch browser.
#[derive(Debug, Deserialize, Serialize)]
pub struct HostTaskDirectoryPage {
    #[serde(flatten)]
    pub workspace: HostWorkspace,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct HostWorkspaceDirectory {
    pub name: String,
    pub path: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct WorkspacePathRequest {
    pub path: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct WorkspaceTrustUpdate {
    pub path: String,
    pub trusted: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorkspaceTrustStatus {
    pub path: String,
    pub trusted: Option<bool>,
}
