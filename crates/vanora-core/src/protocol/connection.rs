//! What a client asks for when it attaches to a session, and which records
//! count against how much it may fall behind.

use serde::{Deserialize, Serialize};

use crate::protocol::RpcOutputRecord;

/// Whether `record` waits for a client that fell behind. Command replies and
/// interactions do not, so an answer or an approval still reaches it.
pub fn is_flow_controlled(record: &RpcOutputRecord) -> bool {
    !matches!(
        record,
        RpcOutputRecord::Response(_)
            | RpcOutputRecord::InteractionRequest(_)
            | RpcOutputRecord::InteractionResolved(_)
    )
}

/// What a client asks for when it attaches to a session: the query options of
/// the single-session route.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SubscriptionOptions {
    /// Replay the events after this cursor before live ones.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<u64>,
    /// Also send snapshots of the session's background subagent runs.
    #[serde(skip_serializing_if = "is_false")]
    pub subagents: bool,
    /// Offer Host task coordination requests to this client. Older frontends
    /// cannot render selection requests, and opting in with the legacy
    /// copy-based flag must not offer the new protocol to them.
    #[serde(rename = "hostDispatchV1", skip_serializing_if = "is_false")]
    pub host_coordination: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub participant_name: Option<String>,
    /// Also send Vanora's extensions to the Pi stream: runtime warnings and
    /// edit previews. A headless run asks for them to report what the agent
    /// reports when it runs in the run's own process.
    #[serde(skip_serializing_if = "is_false")]
    pub vanora_extensions: bool,
    /// Encode messages and session entries in replies the way Pi's JSONL RPC
    /// does, for `vanora --mode rpc`, instead of Vanora's WebSocket form.
    #[serde(skip_serializing_if = "is_false")]
    pub pi_history: bool,
}

fn is_false(value: &bool) -> bool {
    !value
}
