//! The RPC command names shared by the server and the headless CLI runtime.
//!
//! Both transports answer a well-formed record whose `type` they do not know
//! with a failure correlated to its `id` and type, while a known type that
//! fails to decode keeps the generic parse error. Keeping the list here keeps
//! the two transports from drifting apart as commands are added.

use serde_json::Value;

use crate::{
    COMMAND_ABORT, COMMAND_ABORT_BASH, COMMAND_ABORT_RETRY, COMMAND_BASH, COMMAND_CLEAR_QUEUE,
    COMMAND_CLONE, COMMAND_COMPACT, COMMAND_CYCLE_MODEL, COMMAND_CYCLE_THINKING_LEVEL,
    COMMAND_EXPORT_HTML, COMMAND_FOLLOW_UP, COMMAND_FORK, COMMAND_GET_AVAILABLE_MODELS,
    COMMAND_GET_AVAILABLE_THINKING_LEVELS, COMMAND_GET_COMMANDS, COMMAND_GET_ENTRIES,
    COMMAND_GET_FORK_MESSAGES, COMMAND_GET_LAST_ASSISTANT_TEXT, COMMAND_GET_MESSAGES,
    COMMAND_GET_SESSION_STATS, COMMAND_GET_STATE, COMMAND_GET_TREE, COMMAND_NEW_SESSION,
    COMMAND_PROMPT, COMMAND_REPLY_INTERACTION, COMMAND_SET_AUTO_COMPACTION, COMMAND_SET_AUTO_RETRY,
    COMMAND_SET_FOLLOW_UP_MODE, COMMAND_SET_GOAL, COMMAND_SET_MODEL, COMMAND_SET_PERMISSION_PRESET,
    COMMAND_SET_PLAN, COMMAND_SET_SESSION_NAME, COMMAND_SET_STEERING_MODE,
    COMMAND_SET_THINKING_LEVEL, COMMAND_STEER, COMMAND_SWITCH_SESSION,
};

/// Every [`crate::RpcCommand`] type, by its wire name.
pub const RPC_COMMAND_TYPES: &[&str] = &[
    COMMAND_PROMPT,
    COMMAND_STEER,
    COMMAND_FOLLOW_UP,
    COMMAND_ABORT,
    COMMAND_CLEAR_QUEUE,
    COMMAND_SET_STEERING_MODE,
    COMMAND_SET_FOLLOW_UP_MODE,
    COMMAND_SET_THINKING_LEVEL,
    COMMAND_SET_MODEL,
    COMMAND_CYCLE_MODEL,
    COMMAND_GET_AVAILABLE_MODELS,
    COMMAND_CYCLE_THINKING_LEVEL,
    COMMAND_GET_AVAILABLE_THINKING_LEVELS,
    COMMAND_SET_AUTO_COMPACTION,
    COMMAND_SET_AUTO_RETRY,
    COMMAND_ABORT_RETRY,
    COMMAND_REPLY_INTERACTION,
    COMMAND_BASH,
    COMMAND_ABORT_BASH,
    COMMAND_EXPORT_HTML,
    COMMAND_SET_SESSION_NAME,
    COMMAND_SET_GOAL,
    COMMAND_SET_PLAN,
    COMMAND_SET_PERMISSION_PRESET,
    COMMAND_COMPACT,
    COMMAND_NEW_SESSION,
    COMMAND_FORK,
    COMMAND_CLONE,
    COMMAND_SWITCH_SESSION,
    COMMAND_GET_STATE,
    COMMAND_GET_MESSAGES,
    COMMAND_GET_FORK_MESSAGES,
    COMMAND_GET_ENTRIES,
    COMMAND_GET_TREE,
    COMMAND_GET_LAST_ASSISTANT_TEXT,
    COMMAND_GET_SESSION_STATS,
    COMMAND_GET_COMMANDS,
];

/// The `type` of an [`crate::InteractionResponseMessage`] record.
pub const INTERACTION_RESPONSE_RECORD_TYPE: &str = "interaction_response";

/// The `type` of the WebSocket's idempotent [`crate::RpcRequestEnvelope`].
pub const RPC_REQUEST_RECORD_TYPE: &str = "rpc_request";

/// Whether a JSONL input record type is understood: an RPC command or an
/// interaction response.
pub fn is_known_input_record_type(record_type: &str) -> bool {
    record_type == INTERACTION_RESPONSE_RECORD_TYPE || RPC_COMMAND_TYPES.contains(&record_type)
}

/// Whether a WebSocket input record type is understood: a JSONL input record
/// or the idempotent request envelope.
pub fn is_known_websocket_record_type(record_type: &str) -> bool {
    record_type == RPC_REQUEST_RECORD_TYPE || is_known_input_record_type(record_type)
}

/// The `id` and `type` of an input object whose type `is_known` rejects, so
/// the transport can answer it with a correlated "unknown command" failure.
///
/// A known type returns `None`: it failed to decode for another reason and
/// keeps the transport's generic parse error.
pub fn unknown_record_correlation(
    value: &Value,
    is_known: impl Fn(&str) -> bool,
) -> Option<(Option<String>, String)> {
    let object = value.as_object()?;
    let record_type = object.get("type")?.as_str()?;
    if is_known(record_type) {
        return None;
    }
    let id = object.get("id").and_then(Value::as_str).map(str::to_owned);
    Some((id, record_type.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RpcCommand;
    use serde_json::json;

    #[test]
    fn every_listed_command_is_an_rpc_command_type() {
        for name in RPC_COMMAND_TYPES {
            // A bare object with a listed type either decodes or fails on a
            // missing field, never on an unknown variant.
            if let Err(error) = serde_json::from_value::<RpcCommand>(json!({ "type": name })) {
                assert!(
                    !error.to_string().contains("unknown variant"),
                    "{name} is not an RPC command: {error}"
                );
            }
        }
        let unique = RPC_COMMAND_TYPES
            .iter()
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(unique.len(), RPC_COMMAND_TYPES.len());
    }

    #[test]
    fn unknown_records_keep_their_id_and_type() {
        let unknown = json!({"type": "set_theme", "id": "req-1"});
        assert_eq!(
            unknown_record_correlation(&unknown, is_known_input_record_type),
            Some((Some("req-1".to_owned()), "set_theme".to_owned()))
        );
        let malformed_known = json!({"type": "set_goal", "id": "req-2"});
        assert_eq!(
            unknown_record_correlation(&malformed_known, is_known_input_record_type),
            None
        );
        assert_eq!(unknown_record_correlation(&json!("text"), |_| false), None);

        assert!(!is_known_input_record_type(RPC_REQUEST_RECORD_TYPE));
        assert!(is_known_websocket_record_type(RPC_REQUEST_RECORD_TYPE));
        assert!(is_known_input_record_type(INTERACTION_RESPONSE_RECORD_TYPE));
        assert!(is_known_websocket_record_type(COMMAND_SWITCH_SESSION));
    }
}
