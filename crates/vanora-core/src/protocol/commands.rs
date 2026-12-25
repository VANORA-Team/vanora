//! The RPC command names shared by the server and the headless CLI runtime.
//!
//! Both transports answer a well-formed record whose `type` they do not know
//! with a failure correlated to its `id` and type, while a known type that
//! fails to decode keeps the generic parse error. Keeping the list here keeps
//! the two transports from drifting apart as commands are added.

use serde_json::Value;

use crate::protocol::{RpcCommand, *};

macro_rules! rpc_command_names {
    ($($variant:ident => $name:ident),+ $(,)?) => {
        /// Every [`RpcCommand`] type, by its wire name.
        pub const RPC_COMMAND_TYPES: &[&str] = &[$($name),+];

        impl RpcCommand {
            /// Return the wire command name used in its corresponding response.
            pub fn command_name(&self) -> &'static str {
                match self {
                    $(Self::$variant { .. } => $name,)+
                }
            }
        }
    };
}

rpc_command_names! {
    Prompt => COMMAND_PROMPT,
    Steer => COMMAND_STEER,
    FollowUp => COMMAND_FOLLOW_UP,
    Abort => COMMAND_ABORT,
    ClearQueue => COMMAND_CLEAR_QUEUE,
    SetSteeringMode => COMMAND_SET_STEERING_MODE,
    SetFollowUpMode => COMMAND_SET_FOLLOW_UP_MODE,
    SetThinkingLevel => COMMAND_SET_THINKING_LEVEL,
    SetModel => COMMAND_SET_MODEL,
    CycleModel => COMMAND_CYCLE_MODEL,
    GetAvailableModels => COMMAND_GET_AVAILABLE_MODELS,
    GetScopedModels => COMMAND_GET_SCOPED_MODELS,
    SetScopedModels => COMMAND_SET_SCOPED_MODELS,
    CycleThinkingLevel => COMMAND_CYCLE_THINKING_LEVEL,
    GetAvailableThinkingLevels => COMMAND_GET_AVAILABLE_THINKING_LEVELS,
    SetAutoCompaction => COMMAND_SET_AUTO_COMPACTION,
    SetAutoRetry => COMMAND_SET_AUTO_RETRY,
    SetUltracode => COMMAND_SET_ULTRACODE,
    SetImageAutoResize => COMMAND_SET_IMAGE_AUTO_RESIZE,
    SetSubagentRoleModel => COMMAND_SET_SUBAGENT_ROLE_MODEL,
    SetTransport => COMMAND_SET_TRANSPORT,
    SetInstallTelemetry => COMMAND_SET_INSTALL_TELEMETRY,
    SetCompactionTrigger => COMMAND_SET_COMPACTION_TRIGGER,
    GetPlanQuota => COMMAND_GET_PLAN_QUOTA,
    EnableAutomaticTitle => COMMAND_ENABLE_AUTOMATIC_TITLE,
    EnableTerminalTools => COMMAND_ENABLE_TERMINAL_TOOLS,
    AbortRetry => COMMAND_ABORT_RETRY,
    ReplyInteraction => COMMAND_REPLY_INTERACTION,
    Bash => COMMAND_BASH,
    AbortBash => COMMAND_ABORT_BASH,
    ExportHtml => COMMAND_EXPORT_HTML,
    SetSessionName => COMMAND_SET_SESSION_NAME,
    SetEntryLabel => COMMAND_SET_ENTRY_LABEL,
    NavigateTree => COMMAND_NAVIGATE_TREE,
    Checkpoint => COMMAND_CHECKPOINT,
    GetTeam => COMMAND_GET_TEAM,
    JoinTeam => COMMAND_JOIN_TEAM,
    LeaveTeam => COMMAND_LEAVE_TEAM,
    GetWorkflows => COMMAND_GET_WORKFLOWS,
    StopWorkflow => COMMAND_STOP_WORKFLOW,
    GetProcesses => COMMAND_GET_PROCESSES,
    StopProcess => COMMAND_STOP_PROCESS,
    SendTeamMessage => COMMAND_SEND_TEAM_MESSAGE,
    SendSubagentMessage => COMMAND_SEND_SUBAGENT_MESSAGE,
    StopSubagent => COMMAND_STOP_SUBAGENT,
    GetSubagentHistory => COMMAND_GET_SUBAGENT_HISTORY,
    GetTeamSession => COMMAND_GET_TEAM_SESSION,
    GetSubagents => COMMAND_GET_SUBAGENTS,
    SetGoal => COMMAND_SET_GOAL,
    SetPlan => COMMAND_SET_PLAN,
    SetPermissionPreset => COMMAND_SET_PERMISSION_PRESET,
    SetPermissions => COMMAND_SET_PERMISSIONS,
    Compact => COMMAND_COMPACT,
    NewSession => COMMAND_NEW_SESSION,
    Fork => COMMAND_FORK,
    Clone => COMMAND_CLONE,
    SwitchSession => COMMAND_SWITCH_SESSION,
    GetState => COMMAND_GET_STATE,
    GetMessages => COMMAND_GET_MESSAGES,
    GetForkMessages => COMMAND_GET_FORK_MESSAGES,
    GetEntries => COMMAND_GET_ENTRIES,
    GetTree => COMMAND_GET_TREE,
    GetHtmlPreview => COMMAND_GET_HTML_PREVIEW,
    GetLastAssistantText => COMMAND_GET_LAST_ASSISTANT_TEXT,
    GetSessionStats => COMMAND_GET_SESSION_STATS,
    GetCommands => COMMAND_GET_COMMANDS,
    ReloadWorkspaceResources => COMMAND_RELOAD_WORKSPACE_RESOURCES,
    RegisterLocalPlugin => COMMAND_REGISTER_LOCAL_PLUGIN,
    UnregisterLocalPlugin => COMMAND_UNREGISTER_LOCAL_PLUGIN,
}

/// The `type` of an [`crate::protocol::InteractionResponseMessage`] record.
pub const INTERACTION_RESPONSE_RECORD_TYPE: &str = "interaction_response";

/// The `type` of the WebSocket's idempotent [`crate::protocol::RpcRequestEnvelope`].
pub const RPC_REQUEST_RECORD_TYPE: &str = "rpc_request";

/// The `type` of an idempotent envelope that runs its `prompt` command in
/// isolation from the session's interactive conversation.
pub const RPC_ISOLATED_PROMPT_RECORD_TYPE: &str = "rpc_isolated_prompt";

/// Whether this type is a session RPC command or interaction response.
pub fn is_known_input_record_type(record_type: &str) -> bool {
    record_type == INTERACTION_RESPONSE_RECORD_TYPE || RPC_COMMAND_TYPES.contains(&record_type)
}

/// Whether a stdio JSONL record type is understood.
pub fn is_known_stdio_record_type(record_type: &str) -> bool {
    matches!(
        record_type,
        crate::protocol::COMMAND_BROWSER_START
            | crate::protocol::COMMAND_BROWSER_STATUS
            | crate::protocol::COMMAND_BROWSER_STOP
            | crate::protocol::COMMAND_ASK_SIDE_QUESTION
            | crate::protocol::COMMAND_CANCEL_SIDE_QUESTION
            | crate::protocol::COMMAND_GET_SIDE_QUESTIONS
    ) || is_known_input_record_type(record_type)
}

/// Whether a WebSocket input record type is understood: a JSONL input record,
/// an idempotent request envelope, including the isolated-prompt envelope, or
/// a side question.
pub fn is_known_websocket_record_type(record_type: &str) -> bool {
    record_type == RPC_REQUEST_RECORD_TYPE
        || record_type == RPC_ISOLATED_PROMPT_RECORD_TYPE
        || matches!(
            record_type,
            crate::protocol::COMMAND_ASK_SIDE_QUESTION
                | crate::protocol::COMMAND_CANCEL_SIDE_QUESTION
                | crate::protocol::COMMAND_GET_SIDE_QUESTIONS
        )
        || is_known_input_record_type(record_type)
}

/// Parse one text record a session connection receives. The error is the
/// failure response to send back.
pub fn parse_websocket_input(text: &str) -> Result<RpcWebSocketInput, Box<RpcResponse>> {
    // Parse the JSON value first so a well-formed request with an unknown
    // command type can receive a correlated failure instead of a generic
    // parse error. Malformed JSON keeps the uncorrelated "parse" response.
    let value: Value = serde_json::from_str(text)
        .map_err(|error| Box::new(RpcResponse::failure(None, "parse", error.to_string())))?;
    match serde_json::from_value::<RpcWebSocketInput>(value.clone()) {
        Ok(input) => Ok(input),
        Err(error) => {
            if let Some((id, command)) =
                unknown_record_correlation(&value, is_known_websocket_record_type)
            {
                return Err(Box::new(RpcResponse::failure(
                    id,
                    command.clone(),
                    format!("unknown command: {command}"),
                )));
            }
            Err(Box::new(RpcResponse::failure(
                None,
                "parse",
                error.to_string(),
            )))
        }
    }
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
    use serde_json::json;

    #[test]
    fn every_listed_command_is_an_rpc_command_type() {
        for name in RPC_COMMAND_TYPES {
            // A bare object with a listed type either decodes or fails while
            // decoding the variant body (for example on a missing required
            // field). An unknown tag fails at the tag itself, which is the
            // only failure that carries a source position here.
            let probe = json!({ "type": name }).to_string();
            if let Err(error) = serde_json::from_str::<RpcCommand>(&probe) {
                assert_eq!(error.line(), 0, "{name} is not an RPC command: {error}");
            }
        }
        let unique = RPC_COMMAND_TYPES
            .iter()
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(unique.len(), RPC_COMMAND_TYPES.len());
    }

    #[test]
    fn isolated_prompts_stay_websocket_only_envelopes() {
        assert_eq!(RPC_ISOLATED_PROMPT_RECORD_TYPE, "rpc_isolated_prompt");
        assert!(!is_known_input_record_type(RPC_ISOLATED_PROMPT_RECORD_TYPE));
        assert!(!is_known_stdio_record_type(RPC_ISOLATED_PROMPT_RECORD_TYPE));
        assert!(is_known_websocket_record_type(
            RPC_ISOLATED_PROMPT_RECORD_TYPE
        ));
    }
}
