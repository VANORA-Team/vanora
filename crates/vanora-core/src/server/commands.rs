//! Shared Core command catalog and structured command execution.
//!
//! Client-only UI commands (canvas, themes, shortcuts, panel toggles) stay in
//! each client. Commands whose meaning belongs to the session or workspace are
//! described here so every client can validate names, arguments, and
//! availability before dispatching.
//!
//! The owner-only execution route maps a small set of shared commands onto the
//! session worker's existing RPC commands. Runtime state and validation stay in
//! the worker; this module only validates the HTTP request shape and arguments
//! before forwarding them through the same attach and request helpers as the
//! session WebSocket.

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value, json};

use crate::protocol::{PROTOCOL_VERSION, RpcCommand, RpcInputRecord, RpcOutputRecord};
use crate::server::access::{AuthenticatedPrincipal, authenticate, authenticate_host};
use crate::server::http::{
    attach_http_session, ensure_active_saved_session, parse_session_id, session_http_error_response,
};
use crate::server::{ServerState, SessionAccessError, SessionHttpError};

pub(crate) async fn get_commands(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    authenticate_host(&headers, &state)?;
    Ok(Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "commands": shared_commands(),
    })))
}

/// Commands this route can execute against one session worker.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SharedCommand {
    Plan,
    Goal,
    Compact,
    Reload,
    Init,
}

impl SharedCommand {
    const ALL: [Self; 5] = [
        Self::Plan,
        Self::Goal,
        Self::Compact,
        Self::Reload,
        Self::Init,
    ];

    fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "plan" => Some(Self::Plan),
            "goal" => Some(Self::Goal),
            "compact" => Some(Self::Compact),
            "reload" => Some(Self::Reload),
            "init" => Some(Self::Init),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Goal => "goal",
            Self::Compact => "compact",
            Self::Reload => "reload",
            Self::Init => "init",
        }
    }

    fn arguments_hint(self) -> &'static str {
        match self {
            Self::Plan => "on | off | status | set <text>",
            Self::Goal => "status | set <text> | pause | resume | clear",
            Self::Compact => "[instructions]",
            Self::Reload => "",
            Self::Init => "",
        }
    }
}

/// Structured error returned by the command execution route.
#[derive(Debug)]
pub(crate) struct CommandError {
    status: StatusCode,
    code: &'static str,
    message: String,
    retryable: bool,
}

impl CommandError {
    fn new(
        status: StatusCode,
        code: &'static str,
        message: impl Into<String>,
        retryable: bool,
    ) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            retryable,
        }
    }

    fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "command_invalid_request",
            message,
            false,
        )
    }

    fn unknown_command(name: &str) -> Self {
        let supported = SharedCommand::ALL
            .iter()
            .map(|command| command.name())
            .collect::<Vec<_>>()
            .join(", ");
        Self::new(
            StatusCode::BAD_REQUEST,
            "command_unknown",
            format!(
                "Unknown shared command {:?}; supported commands: {supported}",
                name.trim()
            ),
            false,
        )
    }

    fn invalid_arguments(command: SharedCommand, message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "command_invalid_arguments",
            format!(
                "Invalid arguments for {}: {} (expected {})",
                command.name(),
                message.into(),
                command.arguments_hint()
            ),
            false,
        )
    }
}

impl IntoResponse for CommandError {
    fn into_response(self) -> Response {
        session_http_error_response(self.status, self.code, &self.message, self.retryable)
    }
}

fn session_error(error: SessionHttpError) -> CommandError {
    match error {
        SessionHttpError::InvalidSessionId => CommandError::new(
            StatusCode::NOT_FOUND,
            "session_not_found",
            "Invalid session ID",
            false,
        ),
        SessionHttpError::Access(error) => {
            let message = error.to_string();
            match error {
                SessionAccessError::NotFound(_) => {
                    CommandError::new(StatusCode::NOT_FOUND, "session_not_found", message, false)
                }
                SessionAccessError::Archived(_) => {
                    CommandError::new(StatusCode::CONFLICT, "session_archived", message, false)
                }
                SessionAccessError::InUse(_) => {
                    CommandError::new(StatusCode::CONFLICT, "session_in_use", message, false)
                }
                SessionAccessError::Failed(_) => CommandError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "session_restore_failed",
                    message,
                    true,
                ),
            }
        }
        SessionHttpError::Status(status) => CommandError::new(
            status,
            "command_session_error",
            "The session request could not be processed",
            false,
        ),
        _ => CommandError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "command_session_error",
            "The session request could not be processed",
            false,
        ),
    }
}

fn authorize_owner(state: &ServerState, headers: &HeaderMap) -> Result<(), CommandError> {
    let principal = match authenticate(headers, state) {
        Ok(principal) => principal,
        Err(StatusCode::UNAUTHORIZED) => {
            return Err(CommandError::new(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "A valid owner bearer token is required",
                false,
            ));
        }
        Err(status) => {
            return Err(CommandError::new(
                status,
                "authentication_failed",
                "Authentication failed",
                false,
            ));
        }
    };
    match principal {
        AuthenticatedPrincipal::Owner => Ok(()),
        AuthenticatedPrincipal::Paired(_) | AuthenticatedPrincipal::Grant { .. } => {
            Err(CommandError::new(
                StatusCode::FORBIDDEN,
                "owner_required",
                "Only the local owner may execute shared session commands",
                false,
            ))
        }
    }
}

/// Execute one shared command against a session worker.
///
/// Request body: `{"command":"plan|goal|compact|reload","arguments":...}`.
/// `arguments` is optional; a string uses the command syntax advertised by
/// `/v2/commands`, while an object mirrors the command's RPC input.
pub(crate) async fn execute_command(
    State(state): State<ServerState>,
    Path(raw_session_id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Result<Response, CommandError> {
    authorize_owner(&state, &headers)?;
    let ParsedCommand { command, rpc } = parse_execute_request(request)?;
    let session_id = parse_session_id(&raw_session_id).map_err(|_| {
        CommandError::new(
            StatusCode::NOT_FOUND,
            "session_not_found",
            "Invalid session ID",
            false,
        )
    })?;
    let principal = AuthenticatedPrincipal::Owner;
    let session = attach_http_session(&state, &principal, &raw_session_id)
        .await
        .map_err(session_error)?;
    let reply = session
        .request(RpcInputRecord::Command(rpc))
        .await
        .map_err(|error| {
            CommandError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "command_dispatch_failed",
                format!("Could not dispatch the command to the session worker: {error:#}"),
                true,
            )
        })?;
    let Some(RpcOutputRecord::Response(response)) = reply else {
        return Err(CommandError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "command_response_missing",
            "The session worker did not return a command response",
            false,
        ));
    };
    if !response.success {
        return Err(CommandError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "command_failed",
            response
                .error
                .unwrap_or_else(|| "The command failed".to_owned()),
            false,
        ));
    }
    ensure_active_saved_session(&state.sessions, session_id).map_err(session_error)?;
    let body = json!({
        "protocolVersion": PROTOCOL_VERSION,
        "sessionId": session_id.to_string(),
        "command": command.name(),
        "result": response.data.unwrap_or(Value::Null),
    });
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response())
}

#[derive(Debug)]
struct ParsedCommand {
    command: SharedCommand,
    rpc: RpcCommand,
}

fn parse_execute_request(value: Value) -> Result<ParsedCommand, CommandError> {
    let Value::Object(mut object) = value else {
        return Err(CommandError::invalid_request(
            "The request body must be a JSON object with a command field",
        ));
    };
    if let Some(key) = object
        .keys()
        .find(|key| !matches!(key.as_str(), "command" | "arguments"))
    {
        return Err(CommandError::invalid_request(format!(
            "Unknown request field {key:?}; expected command and optional arguments"
        )));
    }
    let command_value = object
        .remove("command")
        .ok_or_else(|| CommandError::invalid_request("The request body requires a command"))?;
    let command_name = command_value
        .as_str()
        .ok_or_else(|| CommandError::invalid_request("The command field must be a string"))?;
    if command_name.trim().is_empty() {
        return Err(CommandError::invalid_request(
            "The command field must not be empty",
        ));
    }
    let command = SharedCommand::parse(command_name)
        .ok_or_else(|| CommandError::unknown_command(command_name))?;
    let arguments = object.remove("arguments").filter(|value| !value.is_null());
    let rpc = build_rpc_command(command, arguments)?;
    Ok(ParsedCommand { command, rpc })
}

fn build_rpc_command(
    command: SharedCommand,
    arguments: Option<Value>,
) -> Result<RpcCommand, CommandError> {
    match command {
        SharedCommand::Plan => Ok(RpcCommand::SetPlan {
            id: None,
            input: plan_input(arguments)?,
        }),
        SharedCommand::Goal => Ok(RpcCommand::SetGoal {
            id: None,
            input: goal_input(arguments)?,
        }),
        SharedCommand::Compact => Ok(RpcCommand::Compact {
            id: None,
            custom_instructions: compact_instructions(arguments)?,
        }),
        SharedCommand::Reload => {
            ensure_no_arguments(command, arguments)?;
            Ok(RpcCommand::ReloadWorkspaceResources { id: None })
        }
        SharedCommand::Init => {
            ensure_no_arguments(command, arguments)?;
            Ok(RpcCommand::Prompt {
                id: None,
                message: "Create a concise AGENTS.md guide for this workspace describing repository layout, build/test commands, and conventions.".to_owned(),
                images: Vec::new(),
                streaming_behavior: None,
                intent: None,
            })
        }
    }
}

fn plan_input(arguments: Option<Value>) -> Result<Value, CommandError> {
    match arguments {
        None => Ok(json!({"action": "status"})),
        Some(Value::String(arguments)) => parse_plan_text(&arguments),
        Some(Value::Object(object)) => parse_plan_object(object),
        Some(_) => Err(CommandError::invalid_arguments(
            SharedCommand::Plan,
            "expected text or an object matching the set_plan RPC input",
        )),
    }
}

fn parse_plan_text(arguments: &str) -> Result<Value, CommandError> {
    let trimmed = arguments.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("status") {
        return Ok(json!({"action": "status"}));
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let verb = parts.next().unwrap_or_default().to_ascii_lowercase();
    let rest = parts.next().unwrap_or_default().trim();
    match verb.as_str() {
        "on" | "enter" | "start" if rest.is_empty() => Ok(json!({"action": "on"})),
        "off" | "exit" | "stop" if rest.is_empty() => Ok(json!({"action": "off"})),
        "set" => {
            if rest.is_empty() {
                Err(CommandError::invalid_arguments(
                    SharedCommand::Plan,
                    "set requires plan text",
                ))
            } else {
                Ok(json!({"action": "set", "plan": rest}))
            }
        }
        _ => Err(CommandError::invalid_arguments(
            SharedCommand::Plan,
            "expected on, off, status, or set <text>",
        )),
    }
}

fn parse_plan_object(mut object: Map<String, Value>) -> Result<Value, CommandError> {
    let action = match object.remove("action") {
        None | Some(Value::Null) => "status".to_owned(),
        Some(Value::String(action)) => action.trim().to_ascii_lowercase(),
        Some(_) => {
            return Err(CommandError::invalid_arguments(
                SharedCommand::Plan,
                "action must be a string",
            ));
        }
    };
    let normalized = match action.as_str() {
        "" | "status" => "status",
        "on" | "enter" | "start" => "on",
        "off" | "exit" | "stop" => "off",
        "set" | "update" => "set",
        _ => {
            return Err(CommandError::invalid_arguments(
                SharedCommand::Plan,
                "action must be on, off, status, or set",
            ));
        }
    };
    if normalized == "set"
        && object
            .get("plan")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_none_or(|plan| plan.is_empty())
    {
        return Err(CommandError::invalid_arguments(
            SharedCommand::Plan,
            "set requires a non-empty plan string",
        ));
    }
    object.insert("action".to_owned(), json!(normalized));
    Ok(Value::Object(object))
}

fn goal_input(arguments: Option<Value>) -> Result<Value, CommandError> {
    match arguments {
        None => Ok(json!({"action": "get"})),
        Some(Value::String(arguments)) => parse_goal_text(&arguments),
        Some(Value::Object(object)) => parse_goal_object(object),
        Some(_) => Err(CommandError::invalid_arguments(
            SharedCommand::Goal,
            "expected text or an object matching the set_goal RPC input",
        )),
    }
}

fn parse_goal_text(arguments: &str) -> Result<Value, CommandError> {
    let trimmed = arguments.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("status")
        || trimmed.eq_ignore_ascii_case("get")
    {
        return Ok(json!({"action": "get"}));
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let verb = parts.next().unwrap_or_default().to_ascii_lowercase();
    let rest = parts.next().unwrap_or_default().trim();
    match verb.as_str() {
        "set" => {
            if rest.is_empty() {
                Err(CommandError::invalid_arguments(
                    SharedCommand::Goal,
                    "set requires an objective",
                ))
            } else {
                Ok(json!({"action": "set", "objective": rest}))
            }
        }
        "pause" | "resume" | "clear" if rest.is_empty() => Ok(json!({"action": verb})),
        _ => Err(CommandError::invalid_arguments(
            SharedCommand::Goal,
            "expected status, set <text>, pause, resume, or clear",
        )),
    }
}

fn parse_goal_object(mut object: Map<String, Value>) -> Result<Value, CommandError> {
    let action = match object.remove("action") {
        Some(Value::String(action)) => action.trim().to_ascii_lowercase(),
        Some(_) => {
            return Err(CommandError::invalid_arguments(
                SharedCommand::Goal,
                "action must be a string",
            ));
        }
        None => {
            return Err(CommandError::invalid_arguments(
                SharedCommand::Goal,
                "action is required",
            ));
        }
    };
    let normalized = match action.as_str() {
        "set" | "update" | "complete" | "block" | "get" | "pause" | "resume" | "clear" | "edit"
        | "replace" | "read_objective" => action.as_str(),
        "status" => "get",
        _ => {
            return Err(CommandError::invalid_arguments(
                SharedCommand::Goal,
                "action must be set, update, complete, block, get, pause, resume, clear, edit, replace, or read_objective",
            ));
        }
    };
    if matches!(normalized, "set" | "replace") {
        let has_objective = ["title", "objective"].iter().any(|key| {
            object
                .get(*key)
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty())
        });
        if !has_objective {
            return Err(CommandError::invalid_arguments(
                SharedCommand::Goal,
                "set requires a non-empty objective",
            ));
        }
    }
    if normalized == "edit"
        && !["title", "objective", "token_budget", "automatic_turn_limit"]
            .iter()
            .any(|key| object.contains_key(*key))
    {
        return Err(CommandError::invalid_arguments(
            SharedCommand::Goal,
            "edit requires an objective, token budget, or automatic turn limit",
        ));
    }
    object.insert("action".to_owned(), json!(normalized));
    Ok(Value::Object(object))
}

fn compact_instructions(arguments: Option<Value>) -> Result<Option<String>, CommandError> {
    match arguments {
        None => Ok(None),
        Some(Value::String(arguments)) => {
            let arguments = arguments.trim();
            Ok((!arguments.is_empty()).then(|| arguments.to_owned()))
        }
        Some(Value::Object(mut object)) => {
            let instructions = object.remove("customInstructions");
            if let Some(key) = object.keys().next() {
                return Err(CommandError::invalid_arguments(
                    SharedCommand::Compact,
                    format!("unknown argument field {key:?}; expected customInstructions"),
                ));
            }
            match instructions {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(instructions)) => {
                    let instructions = instructions.trim();
                    Ok((!instructions.is_empty()).then(|| instructions.to_owned()))
                }
                Some(_) => Err(CommandError::invalid_arguments(
                    SharedCommand::Compact,
                    "customInstructions must be a string",
                )),
            }
        }
        Some(_) => Err(CommandError::invalid_arguments(
            SharedCommand::Compact,
            "expected optional custom instructions text",
        )),
    }
}

fn ensure_no_arguments(
    command: SharedCommand,
    arguments: Option<Value>,
) -> Result<(), CommandError> {
    let empty = match arguments {
        None => true,
        Some(Value::String(arguments)) => arguments.trim().is_empty(),
        Some(Value::Object(object)) => object.is_empty(),
        Some(Value::Null) => true,
        Some(_) => false,
    };
    if empty {
        Ok(())
    } else {
        Err(CommandError::invalid_arguments(
            command,
            "expected no arguments",
        ))
    }
}

fn shared_commands() -> Vec<Value> {
    [
        (
            "plan",
            "Switch or update plan mode",
            "on | off | status | set <text>",
            &[][..],
        ),
        (
            "goal",
            "Manage the session goal",
            "status | set <text> | pause | resume | clear",
            &[][..],
        ),
        (
            "compact",
            "Compact the session context",
            "[instructions]",
            &[][..],
        ),
        (
            "reload",
            "Reload workspace prompts, skills, and instructions",
            "",
            &[][..],
        ),
        (
            "init",
            "Create or update workspace instructions",
            "",
            &[][..],
        ),
        (
            "btw",
            "Ask a side question on this connection only",
            "<question>",
            &["side-question"][..],
        ),
        (
            "checkpoint",
            "Create or restore a checkpoint",
            "create | restore <id>",
            &[][..],
        ),
        (
            "fork",
            "Fork the session at a message",
            "[entryId]",
            &[][..],
        ),
        ("tree", "Show the session branch tree", "", &[][..]),
        ("rename", "Rename the current session", "<title>", &[][..]),
        ("export", "Export the session", "[path]", &[][..]),
        ("import", "Import a session file", "<path>", &[][..]),
        ("model", "Select the active model", "<model>", &[][..]),
        ("thinking", "Set the thinking level", "<level>", &[][..]),
        (
            "permissions",
            "Show or edit permission rules",
            "[scope] [action] [rule]",
            &[][..],
        ),
        ("search", "Search session history", "<query>", &[][..]),
        ("todos", "List session todos", "", &[][..]),
        ("steer", "Steer the active run", "<message>", &[][..]),
        (
            "follow-up",
            "Queue a follow-up message",
            "<message>",
            &[][..],
        ),
        ("team", "Manage the team board", "[action]", &[][..]),
        ("resume", "Resume a saved session", "<sessionId>", &[][..]),
        ("clone", "Clone the current session", "", &[][..]),
        ("new", "Start a new session", "[title]", &[][..]),
        ("image", "Attach an image", "<path>", &[][..]),
        ("copy", "Copy session content", "[target]", &[][..]),
        ("find", "Find in the session", "<query>", &[][..]),
        ("share", "Share the session", "", &[][..]),
        ("trust", "Manage workspace trust", "[workspace]", &[][..]),
        (
            "workspace-trust",
            "Manage workspace trust",
            "[workspace]",
            &[][..],
        ),
        ("sandbox", "Show sandbox status", "", &[][..]),
        ("help", "List available commands", "", &[][..]),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (name, description, arguments, aliases))| {
        json!({
            "name": name,
            "aliases": aliases,
            "description": description,
            "arguments": arguments,
            "availability": "shared",
            "priority": 100 + index,
            "source": "core",
            "executable": true,
        })
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{SessionId, SessionStore, ThinkingSelection};
    use crate::server::grants::SessionGrantPermission;
    use crate::server::http::SESSION_ERROR_CODE_HEADER;
    use axum::body::to_bytes;

    #[test]
    fn shared_command_catalog_is_unique_and_typed() {
        let commands = shared_commands();
        let mut names = std::collections::HashSet::new();
        for command in &commands {
            let name = command["name"].as_str().unwrap();
            assert!(names.insert(name), "duplicate command {name}");
            assert!(command["aliases"].is_array());
            assert!(command["arguments"].is_string());
            assert_eq!(command["source"], "core");
            assert_eq!(command["availability"], "shared");
            assert!(command["executable"].as_bool().unwrap());
        }
        assert!(names.contains("plan"));
        assert!(names.contains("goal"));
        assert!(names.contains("compact"));
        assert!(names.contains("reload"));
        assert!(!names.contains("canvas"));
        for command in SharedCommand::ALL {
            let entry = commands
                .iter()
                .find(|entry| entry["name"] == command.name())
                .unwrap_or_else(|| panic!("missing shared command {}", command.name()));
            assert_eq!(
                entry["arguments"],
                command.arguments_hint(),
                "catalog arguments for {}",
                command.name()
            );
        }
    }

    #[test]
    fn execute_request_maps_supported_commands_to_session_rpc() {
        let cases = [
            (
                json!({"command": "plan"}),
                RpcCommand::SetPlan {
                    id: None,
                    input: json!({"action": "status"}),
                },
            ),
            (
                json!({"command": "plan", "arguments": "on"}),
                RpcCommand::SetPlan {
                    id: None,
                    input: json!({"action": "on"}),
                },
            ),
            (
                json!({"command": "plan", "arguments": "set investigate the failure"}),
                RpcCommand::SetPlan {
                    id: None,
                    input: json!({"action": "set", "plan": "investigate the failure"}),
                },
            ),
            (
                json!({"command": "plan", "arguments": {"action": "off"}}),
                RpcCommand::SetPlan {
                    id: None,
                    input: json!({"action": "off"}),
                },
            ),
            (
                json!({"command": "goal"}),
                RpcCommand::SetGoal {
                    id: None,
                    input: json!({"action": "get"}),
                },
            ),
            (
                json!({"command": "goal", "arguments": "set ship the release"}),
                RpcCommand::SetGoal {
                    id: None,
                    input: json!({"action": "set", "objective": "ship the release"}),
                },
            ),
            (
                json!({"command": "goal", "arguments": "pause"}),
                RpcCommand::SetGoal {
                    id: None,
                    input: json!({"action": "pause"}),
                },
            ),
            (
                json!({"command": "goal", "arguments": {"action": "resume"}}),
                RpcCommand::SetGoal {
                    id: None,
                    input: json!({"action": "resume"}),
                },
            ),
            (
                json!({"command": "compact"}),
                RpcCommand::Compact {
                    id: None,
                    custom_instructions: None,
                },
            ),
            (
                json!({"command": "compact", "arguments": "focus on the tests"}),
                RpcCommand::Compact {
                    id: None,
                    custom_instructions: Some("focus on the tests".to_owned()),
                },
            ),
            (
                json!({"command": "compact", "arguments": {"customInstructions": "keep paths"}}),
                RpcCommand::Compact {
                    id: None,
                    custom_instructions: Some("keep paths".to_owned()),
                },
            ),
            (
                json!({"command": "reload"}),
                RpcCommand::ReloadWorkspaceResources { id: None },
            ),
        ];
        for (request, expected) in cases {
            let parsed = parse_execute_request(request.clone())
                .unwrap_or_else(|error| panic!("{request}: {error:?}"));
            assert_eq!(parsed.rpc, expected, "{request}");
        }
    }

    #[test]
    fn execute_request_rejects_unknown_commands_and_invalid_arguments() {
        let unknown = parse_execute_request(json!({"command": "canvas"})).unwrap_err();
        assert_eq!(unknown.status, StatusCode::BAD_REQUEST);
        assert_eq!(unknown.code, "command_unknown");
        assert!(unknown.message.contains("plan"));
        assert!(unknown.message.contains("reload"));

        for request in [
            json!({"command": "plan", "arguments": "bogus"}),
            json!({"command": "plan", "arguments": "set"}),
            json!({"command": "plan", "arguments": "set   "}),
            json!({"command": "plan", "arguments": {"action": "bogus"}}),
            json!({"command": "plan", "arguments": {"action": "set"}}),
            json!({"command": "goal", "arguments": "bogus"}),
            json!({"command": "goal", "arguments": "set"}),
            json!({"command": "goal", "arguments": "pause now"}),
            json!({"command": "goal", "arguments": {"action": "bogus"}}),
            json!({"command": "goal", "arguments": {"action": "set"}}),
            json!({"command": "compact", "arguments": 7}),
            json!({"command": "compact", "arguments": {"customInstructions": 7}}),
            json!({"command": "reload", "arguments": "now"}),
            json!({"command": "reload", "arguments": {"action": "now"}}),
        ] {
            let error = parse_execute_request(request.clone()).unwrap_err();
            assert_eq!(error.status, StatusCode::BAD_REQUEST, "{request}");
            assert_eq!(error.code, "command_invalid_arguments", "{request}");
        }

        for request in [
            json!({}),
            json!({"command": 1}),
            json!({"command": "  "}),
            json!({"command": "plan", "extra": true}),
            json!(["plan"]),
        ] {
            let error = parse_execute_request(request.clone()).unwrap_err();
            assert_eq!(error.status, StatusCode::BAD_REQUEST, "{request}");
            assert_eq!(error.code, "command_invalid_request", "{request}");
        }
    }

    struct TestState {
        _directory: tempfile::TempDir,
        state: ServerState,
    }

    fn owner_headers(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        headers
    }

    async fn test_state() -> TestState {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut config = crate::server::sessions::test_config::test_config(
            &workspace,
            "gpt-4o-mini",
            ThinkingSelection::Unspecified,
        );
        config.agent_user_dir = directory.path().join("user/agents");
        let sessions =
            crate::server::SessionManager::new(SessionStore::project(&workspace), config);
        let state = crate::server::http::lan_state_for_test(
            sessions.clone(),
            &directory.path().join("grants.sqlite"),
        )
        .unwrap();
        TestState {
            _directory: directory,
            state,
        }
    }

    async fn json_response(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn error_response(error: CommandError) -> (StatusCode, Value) {
        let response = error.into_response();
        let header_code = response.headers()[SESSION_ERROR_CODE_HEADER]
            .to_str()
            .unwrap()
            .to_owned();
        let (status, value) = json_response(response).await;
        assert_eq!(value["error"]["code"], header_code);
        (status, value)
    }

    #[tokio::test]
    async fn execute_command_requires_owner_and_existing_session() {
        let test = test_state().await;
        let session = test.state.sessions.create_session().unwrap();
        let session_id = session.session_id().to_string();
        let owner = owner_headers(&test.state.owner_token);
        let request = json!({"command": "plan", "arguments": "status"});

        let unauthorized = execute_command(
            State(test.state.clone()),
            Path(session_id.clone()),
            HeaderMap::new(),
            Json(request.clone()),
        )
        .await
        .unwrap_err();
        let (status, body) = error_response(unauthorized).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], "unauthorized");

        let grant = test
            .state
            .grants
            .create(session.session_id(), SessionGrantPermission::View, None)
            .unwrap();
        let forbidden = execute_command(
            State(test.state.clone()),
            Path(session_id.clone()),
            owner_headers(&grant.bearer_token),
            Json(request.clone()),
        )
        .await
        .unwrap_err();
        let (status, body) = error_response(forbidden).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"]["code"], "owner_required");

        let unknown = execute_command(
            State(test.state.clone()),
            Path(session_id.clone()),
            owner.clone(),
            Json(json!({"command": "canvas"})),
        )
        .await
        .unwrap_err();
        let (status, body) = error_response(unknown).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "command_unknown");

        let invalid = execute_command(
            State(test.state.clone()),
            Path(session_id.clone()),
            owner.clone(),
            Json(json!({"command": "goal", "arguments": "set"})),
        )
        .await
        .unwrap_err();
        let (status, body) = error_response(invalid).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "command_invalid_arguments");

        let missing = execute_command(
            State(test.state.clone()),
            Path(SessionId::new().to_string()),
            owner,
            Json(request),
        )
        .await
        .unwrap_err();
        let (status, body) = error_response(missing).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"]["code"], "session_not_found");

        test.state.sessions.shutdown_workers().await.unwrap();
    }

    #[tokio::test]
    async fn execute_command_dispatches_shared_commands_to_the_session_worker() {
        let test = test_state().await;
        let session = test.state.sessions.create_session().unwrap();
        let session_id = session.session_id().to_string();
        let headers = owner_headers(&test.state.owner_token);
        let call = |body: Value| {
            execute_command(
                State(test.state.clone()),
                Path(session_id.clone()),
                headers.clone(),
                Json(body),
            )
        };

        let response = call(json!({"command": "plan", "arguments": "on"}))
            .await
            .unwrap();
        let (status, body) = json_response(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(body["sessionId"], session_id);
        assert_eq!(body["command"], "plan");
        assert_eq!(body["result"]["active"], true);

        let response = call(json!({"command": "plan", "arguments": "set write tests"}))
            .await
            .unwrap();
        let (status, body) = json_response(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["result"]["active"], true);
        assert_eq!(body["result"]["plan"], "write tests");

        let response = call(json!({"command": "plan", "arguments": "status"}))
            .await
            .unwrap();
        let (status, body) = json_response(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["result"]["active"], true);
        assert_eq!(body["result"]["plan"], "write tests");

        let response = call(json!({"command": "plan", "arguments": "off"}))
            .await
            .unwrap();
        let (status, body) = json_response(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["result"]["active"], false);

        let response = call(json!({"command": "goal", "arguments": "status"}))
            .await
            .unwrap();
        let (status, body) = json_response(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["command"], "goal");
        assert_eq!(body["result"]["message"], "No current goal.");

        let response = call(json!({"command": "reload"})).await.unwrap();
        let (status, body) = json_response(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["command"], "reload");
        assert!(body["result"].get("contextChanged").is_some());
        assert!(body["result"].get("commandCatalog").is_some());

        // An empty session cannot be compacted, so the worker returns its
        // structured failure through the same dispatch path without a model call.
        let error = call(json!({"command": "compact"})).await.unwrap_err();
        let (status, body) = error_response(error).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], "command_failed");
        assert!(!body["error"]["message"].as_str().unwrap().is_empty());

        test.state.sessions.shutdown_workers().await.unwrap();
    }
    #[test]
    fn init_maps_to_the_shared_agents_guide_prompt() {
        let parsed = parse_execute_request(json!({"command": "init"})).unwrap();
        assert_eq!(parsed.command, SharedCommand::Init);
        match parsed.rpc {
            RpcCommand::Prompt { message, .. } => {
                assert!(message.contains("AGENTS.md"));
                assert!(message.contains("build/test commands"));
            }
            other => panic!("unexpected RPC command: {other:?}"),
        }
        assert!(parse_execute_request(json!({"command": "init", "arguments": "extra"})).is_err());
    }
}
