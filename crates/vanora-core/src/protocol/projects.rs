//! Projects: named groups of working directories with shared shell
//! environment variables, edited over the Core's HTTP API.

use serde::{Deserialize, Serialize};

/// One Project as a client sees it. Values of vault variables are replaced
/// by [`MASKED_VALUE`]; only the owning Core reads the real ones.
pub const MASKED_VALUE: &str = "\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}";

/// One Project with its directories and environment.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    pub id: String,
    pub name: String,
    /// Canonical directories on the Core's host, all peers.
    pub directories: Vec<String>,
    /// Environment variables with their values. A client that may edit the
    /// Project receives values; a read-only view receives masks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variables: Vec<ProjectVariable>,
}

/// One environment variable.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectVariable {
    pub name: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub vault: bool,
}

/// `POST /v2/projects` and `PATCH /v2/projects/{id}` bodies.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProjectEdit {
    pub name: Option<String>,
    /// Directories to set, replacing the previous list. Absolute paths on the
    /// Core's host; the Core canonicalizes and validates them.
    pub directories: Option<Vec<String>>,
    /// Variables to set, replacing the previous list. An omitted field keeps
    /// the previous variables, so a directory edit does not need to resend
    /// secret values it cannot read.
    pub variables: Option<Vec<ProjectVariable>>,
}

impl ProjectEdit {
    pub fn is_empty(&self) -> bool {
        self.name.is_none() && self.directories.is_none() && self.variables.is_none()
    }
}

impl From<Project> for ProjectEdit {
    fn from(project: Project) -> Self {
        Self {
            name: Some(project.name),
            directories: Some(project.directories),
            variables: Some(project.variables),
        }
    }
}

/// The trust status of one Project directory, as creation reports it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectDirectoryStatus {
    pub path: String,
    /// `None` means the directory has not been reviewed.
    pub trusted: Option<bool>,
}

/// `POST /v2/projects/{id}/sessions`: open a conversation in one of the
/// Project's directories.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSessionRequest {
    /// Canonical directory of the Project the conversation starts in.
    pub directory: String,
    /// The `vanora serve` options that configure this conversation. Only the
    /// owner may send them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub launch: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}
