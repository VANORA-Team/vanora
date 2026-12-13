//! JSON-RPC framing and error types for MCP.

use std::{collections::HashSet, fmt, sync::atomic::Ordering};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::{
    LATEST_PROTOCOL_VERSION, MAX_TOOL_LIST_PAGES,
    transport::{HttpTransportState, ProgressState},
};

pub(super) fn validate_initialize_result(result: &Value) -> Result<&str> {
    let selected_version = result
        .get("protocolVersion")
        .and_then(Value::as_str)
        .context("MCP initialize result has no protocolVersion")?;
    if !matches!(
        selected_version,
        "2025-11-25" | "2025-06-18" | "2025-03-26" | "2024-11-05"
    ) {
        bail!("MCP server selected unsupported protocol version {selected_version:?}");
    }
    if result
        .get("capabilities")
        .and_then(Value::as_object)
        .is_none()
        || result
            .pointer("/serverInfo/name")
            .and_then(Value::as_str)
            .is_none()
        || result
            .pointer("/serverInfo/version")
            .and_then(Value::as_str)
            .is_none()
    {
        bail!("MCP initialize result must include capabilities and serverInfo.name");
    }
    Ok(selected_version)
}

pub(super) fn initialize_params() -> Value {
    json!({
        "protocolVersion": LATEST_PROTOCOL_VERSION,
        // Advertise roots support so servers may ask for the (currently empty)
        // root list. Vanora returns an empty list rather than inventing roots.
        "capabilities": {"roots": {}},
        "clientInfo": {"name":"vanora","version":env!("CARGO_PKG_VERSION")}
    })
}

pub(super) fn cancelled_notification(request_id: u64, reason: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": {
            "requestId": request_id,
            "reason": reason,
        }
    })
}

/// A server-to-client request and the JSON-RPC reply it requires. `None` means
/// the message is a notification (or otherwise needs no reply).
pub(super) fn server_request_reply(message: &Value) -> Option<Value> {
    let id = message.get("id").filter(|id| !id.is_null())?;
    let method = message.get("method").and_then(Value::as_str)?;
    Some(match method {
        "ping" => json!({"jsonrpc":"2.0","id":id,"result":{}}),
        // Vanora does not configure filesystem roots; an empty list is the
        // valid minimal response for a client that advertises roots support.
        "roots/list" => json!({"jsonrpc":"2.0","id":id,"result":{"roots":[]}}),
        _ => json!({
            "jsonrpc":"2.0",
            "id":id,
            "error":{
                "code":-32601,
                "message":format!("Method not found: {method}")
            }
        }),
    })
}

#[derive(Default)]
pub(super) struct JsonRpcDispatch {
    /// Result of a response to one of our requests.
    pub(super) response: Option<Value>,
    /// Reply that must be sent back for a server-initiated request.
    pub(super) reply: Option<Value>,
}

pub(super) fn jsonrpc_id_matches(id: Option<&Value>, expected_id: u64) -> bool {
    match id {
        Some(Value::Number(number)) => number.as_u64() == Some(expected_id),
        Some(Value::String(text)) => {
            !text.starts_with('+')
                && text.parse::<u64>() == Ok(expected_id)
                && text == &expected_id.to_string()
        }
        _ => false,
    }
}

/// Handle a JSON-RPC message from a POST SSE body or the server-to-client GET
/// stream. Notifications update progress, logging, and list-change state;
/// server requests produce a reply; a response to one of our requests is
/// returned in `response`.
pub(super) fn dispatch_jsonrpc_message(
    message: &Value,
    expected_id: Option<u64>,
    state: Option<&HttpTransportState>,
    progress: Option<&ProgressState>,
    server: Option<&str>,
) -> Result<JsonRpcDispatch> {
    if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        bail!("MCP server returned a message without jsonrpc=\"2.0\"");
    }
    if let Some(method) = message.get("method").and_then(Value::as_str) {
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        match method {
            "notifications/progress" => {
                if let Some(progress) = progress {
                    progress.mark(&params);
                }
            }
            "notifications/message" => {
                if let Some(state) = state {
                    let level = params
                        .get("level")
                        .and_then(Value::as_str)
                        .unwrap_or("info");
                    let logger = params.get("logger").and_then(Value::as_str);
                    let data = params.get("data").unwrap_or(&Value::Null);
                    let text = match data {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    };
                    let prefix = match server {
                        Some(server) => format!("MCP server {server:?} log"),
                        None => "MCP log".to_owned(),
                    };
                    let line = match logger.filter(|logger| !logger.is_empty()) {
                        Some(logger) => format!("{prefix} [{level}] {logger}: {text}"),
                        None => format!("{prefix} [{level}]: {text}"),
                    };
                    if let Ok(mut logs) = state.logs.lock() {
                        if logs.len() >= 50 {
                            logs.remove(0);
                        }
                        logs.push(line);
                    }
                }
            }
            "notifications/tools/list_changed" => {
                if let Some(state) = state {
                    state.tools_changed.store(true, Ordering::Release);
                }
            }
            "notifications/resources/list_changed" => {
                if let Some(state) = state {
                    state.resources_changed.store(true, Ordering::Release);
                }
            }
            "notifications/prompts/list_changed" => {
                if let Some(state) = state {
                    state.prompts_changed.store(true, Ordering::Release);
                }
            }
            _ => {}
        }
        return Ok(JsonRpcDispatch {
            response: None,
            reply: server_request_reply(message),
        });
    }
    let Some(expected_id) = expected_id else {
        return Ok(JsonRpcDispatch::default());
    };
    if !jsonrpc_id_matches(message.get("id"), expected_id) {
        return Ok(JsonRpcDispatch::default());
    }
    match (message.get("result"), message.get("error")) {
        (Some(result), None) => Ok(JsonRpcDispatch {
            response: Some(result.clone()),
            reply: None,
        }),
        (None, Some(error)) => Err(anyhow::Error::new(McpRemoteError {
            code: error
                .get("code")
                .and_then(Value::as_i64)
                .context("MCP JSON-RPC error has no integer code")?,
            message: error
                .get("message")
                .and_then(Value::as_str)
                .context("MCP JSON-RPC error has no message")?
                .to_owned(),
        })),
        _ => bail!("MCP JSON-RPC response must contain either result or error"),
    }
}

pub(super) fn parse_jsonrpc_response(message: &Value, expected_id: u64) -> Result<Option<Value>> {
    Ok(dispatch_jsonrpc_message(message, Some(expected_id), None, None, None)?.response)
}

#[derive(Debug)]
pub(super) struct McpRemoteError {
    pub(super) code: i64,
    pub(super) message: String,
}

#[derive(Debug)]
pub(super) struct McpSessionExpiredError {
    pub(super) detail: String,
}

#[derive(Debug)]
pub(super) struct McpAuthRequiredError {
    pub(super) server: String,
    pub(super) status: reqwest::StatusCode,
    pub(super) detail: String,
    pub(super) www_authenticate: Option<String>,
    pub(super) refresh_error: Option<String>,
}

impl fmt::Display for McpAuthRequiredError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "MCP server {:?} requires authentication (HTTP {}): {}",
            self.server, self.status, self.detail
        )?;
        if let Some(challenge) = &self.www_authenticate {
            write!(formatter, "; WWW-Authenticate: {challenge}")?;
        }
        if let Some(refresh_error) = &self.refresh_error {
            write!(
                formatter,
                "; provider credential refresh failed: {refresh_error}"
            )?;
        }
        formatter.write_str(
            "; supported credential sources: static `headers` (for example `headers.Authorization`), a provider credential through `auth.provider` (a logged-in provider token, refreshed when the OAuth credential is expired), or a header value expanded from an environment variable such as `${MCP_TOKEN}`; interactive OAuth login is not implemented",
        )
    }
}

impl std::error::Error for McpAuthRequiredError {}

#[derive(Debug)]
pub(super) struct McpHttpStatusError {
    pub(super) status: reqwest::StatusCode,
    pub(super) detail: String,
}

impl fmt::Display for McpHttpStatusError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.detail)
    }
}

impl std::error::Error for McpHttpStatusError {}

impl fmt::Display for McpSessionExpiredError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "MCP HTTP session expired: {}", self.detail)
    }
}

impl std::error::Error for McpSessionExpiredError {}

impl fmt::Display for McpRemoteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "MCP JSON-RPC error {}: {}",
            self.code, self.message
        )
    }
}

impl std::error::Error for McpRemoteError {}

pub(super) fn tool_page_cursor(
    page: &Value,
    page_number: usize,
    cursors: &mut HashSet<String>,
) -> Result<Option<String>> {
    let Some(next_cursor) = page
        .get("nextCursor")
        .and_then(Value::as_str)
        .filter(|cursor| !cursor.is_empty())
        .map(str::to_owned)
    else {
        return Ok(None);
    };
    if !cursors.insert(next_cursor.clone()) {
        bail!("MCP tools/list returned duplicate cursor {next_cursor:?}");
    }
    if page_number + 1 >= MAX_TOOL_LIST_PAGES {
        bail!("MCP tools/list exceeded {MAX_TOOL_LIST_PAGES} pages");
    }
    Ok(Some(next_cursor))
}
