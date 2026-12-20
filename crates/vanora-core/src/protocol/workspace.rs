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

/// `POST /v2/workspaces/sessions`: open a conversation in a folder.
#[derive(Debug, Deserialize, Serialize)]
pub struct WorkspaceSessionRequest {
    pub path: String,
    /// The `vanora serve` options that configure this conversation as they
    /// would configure a whole Core, such as `--api-key` or `--plugin`. Only
    /// the owner may send them; an empty list opens an ordinary conversation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub launch: Vec<String>,
    /// A saved conversation to open in `path` instead of the folder it
    /// recorded, as `vanora --resume ID --tool-dir DIR` does; one a client
    /// already has open keeps its folder. Only the owner may send it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<String>,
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
