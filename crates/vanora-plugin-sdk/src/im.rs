//! Events for a channel's `agentService` provider, delivered via `handle_service`.

use serde::{Deserialize, Serialize};

/// Both `message` and `wake` carry the same opaque routing identities. Only a
/// submitted prompt exposes its `submissionRef` to the `before_agent_start` hook.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentEvent {
    pub instance: String,
    pub binding: String,
    pub session_id: String,
    pub submission_ref: String,
    pub event_id: String,
    pub owner: bool,
    pub mentioned: bool,
    pub group: bool,
    pub text: String,
    pub now_ms: i64,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentAction {
    Pass,
    Prompt,
    Reply,
    Ignore,
}

/// `prompt` and `reply` require text. A positive delay replaces the owner's
/// pending wake for this binding, zero cancels it. Omit to leave it unchanged.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentDecision {
    pub action: AgentAction,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wake_after_ms: Option<u64>,
}
