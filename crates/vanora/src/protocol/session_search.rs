//! Read-only history search shared by Core clients.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionSearchRole {
    User,
    Assistant,
    Compaction,
    /// The session name matched. The hit points at its newest visible entry.
    Title,
}

/// A bounded excerpt with the IDs needed to open its source.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSearchHit<S = String, E = String> {
    pub session_id: S,
    pub entry_id: E,
    pub session_name: Option<String>,
    /// The browser uses this title fallback for unnamed sessions. It is omitted
    /// from serialized CLI and model search results.
    #[serde(skip)]
    pub session_preview: Option<String>,
    pub created_at_ms: u64,
    pub role: SessionSearchRole,
    pub snippet: String,
}

/// The visible text of a saved entry and its position in the history.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSearchEntry<E = String> {
    pub entry_id: E,
    pub role: SessionSearchRole,
    pub text: String,
    pub created_at_ms: u64,
}

/// A read-only conversation view with the selected search match.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSearchContext<S = String, E = String> {
    pub session_id: S,
    pub session_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_preview: Option<String>,
    pub entries: Vec<SessionSearchEntry<E>>,
    pub selected: usize,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SessionSearchRequest {
    pub query: String,
    pub limit: Option<usize>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSearchResponse<S = String, E = String> {
    pub protocol_version: u32,
    pub hits: Vec<SessionSearchResponseHit<S, E>>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSearchResponseHit<S = String, E = String> {
    #[serde(flatten)]
    pub hit: SessionSearchHit<S, E>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_preview: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSearchReadResponse<S = String, E = String> {
    pub protocol_version: u32,
    pub context: SessionSearchContext<S, E>,
}
