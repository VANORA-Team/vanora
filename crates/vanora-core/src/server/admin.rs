//! Local owner administration routes for tools, permissions, MCP servers, and
//! custom model providers.
//!
//! Every route authenticates a host principal with the Core owner token or a
//! paired device. Mutating routes require the owner principal. Workspace
//! arguments must be absolute and resolve to a canonical directory.

use std::{
    collections::HashSet,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    sync::Arc,
};

use axum::{
    Json,
    body::Bytes,
    extract::{Path as RoutePath, Query, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::protocol::PROTOCOL_VERSION;
use crate::runtime::{
    McpConfig, McpServerConfig, McpToolExposure, ModelConfig, edit_settings_value_at,
    permissions::{self, PermissionRules, RuleMatcher, SessionPermissions},
    plugins::PluginManager,
    read_settings_value_at,
    workspace_trust::resolve_workspace,
};
use crate::server::ServerState;
use crate::server::access::{AuthenticatedPrincipal, authenticate_host};
use crate::server::http::session_http_error_response;

const REDACTED: &str = "<redacted>";
/// Stands for a hidden value in the query of an address, where angle brackets
/// would be escaped.
const REDACTED_IN_URL: &str = "REDACTED";

#[derive(Debug)]
pub(crate) struct AdminError {
    status: StatusCode,
    code: &'static str,
    message: String,
    retryable: bool,
}

impl AdminError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            retryable: false,
        }
    }
}

impl IntoResponse for AdminError {
    fn into_response(self) -> Response {
        session_http_error_response(self.status, self.code, &self.message, self.retryable)
    }
}

fn bad_request(code: &'static str, message: impl Into<String>) -> AdminError {
    AdminError::new(StatusCode::BAD_REQUEST, code, message)
}

fn not_found(code: &'static str, message: impl Into<String>) -> AdminError {
    AdminError::new(StatusCode::NOT_FOUND, code, message)
}

fn forbidden(code: &'static str, message: impl Into<String>) -> AdminError {
    AdminError::new(StatusCode::FORBIDDEN, code, message)
}

fn internal_error(code: &'static str, message: impl Into<String>) -> AdminError {
    AdminError::new(StatusCode::INTERNAL_SERVER_ERROR, code, message)
}

fn json_response(value: Value) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(value)).into_response()
}

async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, AdminError> + Send + 'static,
) -> Result<T, AdminError> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|error| {
            eprintln!("vanora: admin task failed: {error}");
            internal_error("admin_task_failed", "The administration operation failed")
        })?
}

fn host_principal(
    state: &ServerState,
    headers: &HeaderMap,
) -> Result<AuthenticatedPrincipal, AdminError> {
    authenticate_host(headers, state).map_err(|status| match status {
        StatusCode::UNAUTHORIZED => AdminError::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "A valid host bearer token is required",
        ),
        StatusCode::FORBIDDEN => AdminError::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Host access is not permitted for this principal",
        ),
        other => AdminError::new(other, "host_auth_failed", "Host authentication failed"),
    })
}

fn owner_principal(state: &ServerState, headers: &HeaderMap) -> Result<(), AdminError> {
    match host_principal(state, headers)? {
        AuthenticatedPrincipal::Owner => Ok(()),
        AuthenticatedPrincipal::Paired(_) | AuthenticatedPrincipal::Grant { .. } => Err(forbidden(
            "owner_required",
            "Only the local owner may modify this configuration",
        )),
    }
}

fn parse_json_body(bytes: &Bytes) -> Result<Value, AdminError> {
    if bytes.is_empty() {
        return Err(bad_request(
            "request_body_required",
            "A JSON request body is required",
        ));
    }
    serde_json::from_slice(bytes).map_err(|error| {
        bad_request(
            "request_invalid",
            format!("Invalid JSON request body: {error}"),
        )
    })
}

fn parse_optional_json_body(bytes: &Bytes) -> Result<Option<Value>, AdminError> {
    if bytes.is_empty() || bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    serde_json::from_slice(bytes).map(Some).map_err(|error| {
        bad_request(
            "request_invalid",
            format!("Invalid JSON request body: {error}"),
        )
    })
}

fn path_text(path: &Path) -> Result<String, AdminError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| bad_request("workspace_path_invalid", "Workspace path is not UTF-8"))
}

fn resolve_workspace_argument(
    default_workspace: &Path,
    requested: Option<&str>,
) -> Result<PathBuf, AdminError> {
    let path = match requested {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(bad_request(
                    "workspace_path_invalid",
                    "Workspace path must not be empty",
                ));
            }
            let path = PathBuf::from(trimmed);
            if !path.is_absolute() {
                return Err(bad_request(
                    "workspace_path_invalid",
                    "Workspace path must be absolute",
                ));
            }
            path
        }
        None => {
            if !default_workspace.is_absolute() {
                return Err(bad_request(
                    "workspace_path_invalid",
                    "Workspace path must be absolute",
                ));
            }
            default_workspace.to_path_buf()
        }
    };
    resolve_workspace(&path).map_err(workspace_error)
}

fn workspace_error(error: anyhow::Error) -> AdminError {
    if let Some(io) = error.downcast_ref::<std::io::Error>() {
        return match io.kind() {
            std::io::ErrorKind::NotFound => not_found(
                "workspace_not_found",
                format!("Workspace directory was not found: {error:#}"),
            ),
            std::io::ErrorKind::PermissionDenied => forbidden(
                "workspace_forbidden",
                format!("Workspace directory is not accessible: {error:#}"),
            ),
            std::io::ErrorKind::InvalidInput | std::io::ErrorKind::NotADirectory => {
                bad_request("workspace_path_invalid", format!("{error:#}"))
            }
            _ => internal_error(
                "workspace_invalid",
                format!("Could not resolve workspace directory: {error:#}"),
            ),
        };
    }
    let message = format!("{error:#}");
    if message.contains("is not a directory") || message.contains("resolve workspace directory") {
        bad_request("workspace_path_invalid", message)
    } else {
        eprintln!("vanora: admin workspace error: {message}");
        internal_error(
            "workspace_invalid",
            "Could not resolve the workspace directory",
        )
    }
}

/// Resolve `<workspace>/.vanora/<filename>` without following a symlink outside
/// the canonical workspace.
fn workspace_config_path(workspace: &Path, filename: &str) -> Result<PathBuf, AdminError> {
    let dir = workspace.join(".vanora");
    match fs::symlink_metadata(&dir) {
        Ok(_) => {
            let resolved_dir = dunce::canonicalize(&dir).map_err(|error| {
                bad_request(
                    "project_config_outside_workspace",
                    format!(
                        "Could not resolve project configuration directory {}: {error}",
                        dir.display()
                    ),
                )
            })?;
            if !resolved_dir.starts_with(workspace) || !resolved_dir.is_dir() {
                return Err(bad_request(
                    "project_config_outside_workspace",
                    "The project configuration directory must be inside the workspace",
                ));
            }
            let file = resolved_dir.join(filename);
            match fs::symlink_metadata(&file) {
                Ok(_) => {
                    let resolved_file = dunce::canonicalize(&file).map_err(|error| {
                        bad_request(
                            "project_config_outside_workspace",
                            format!(
                                "Could not resolve project configuration file {}: {error}",
                                file.display()
                            ),
                        )
                    })?;
                    if !resolved_file.starts_with(workspace) || !resolved_file.is_file() {
                        return Err(bad_request(
                            "project_config_outside_workspace",
                            "The project configuration file must be inside the workspace",
                        ));
                    }
                    Ok(resolved_file)
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(file),
                Err(error) => Err(map_io_error(
                    "project_config_invalid",
                    "read project configuration",
                    error,
                )),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(dir.join(filename)),
        Err(error) => Err(map_io_error(
            "project_config_invalid",
            "read project configuration directory",
            error,
        )),
    }
}

fn map_io_error(code: &'static str, action: &str, error: std::io::Error) -> AdminError {
    match error.kind() {
        std::io::ErrorKind::NotFound => not_found(code, format!("Could not {action}: {error}")),
        std::io::ErrorKind::PermissionDenied => {
            forbidden(code, format!("Could not {action}: {error}"))
        }
        std::io::ErrorKind::InvalidInput | std::io::ErrorKind::NotADirectory => {
            bad_request(code, format!("Could not {action}: {error}"))
        }
        _ => internal_error(code, format!("Could not {action}: {error}")),
    }
}

fn map_config_edit_error(code: &'static str, error: anyhow::Error) -> AdminError {
    let message = format!("{error:#}");
    if message.contains("mcp_server_not_found")
        || message.contains("permission_rule_not_found")
        || message.contains("model_provider_not_found")
    {
        let not_found_code = if message.contains("mcp_server_not_found") {
            "mcp_server_not_found"
        } else if message.contains("permission_rule_not_found") {
            "permission_rule_not_found"
        } else {
            "model_provider_not_found"
        };
        return not_found(not_found_code, message);
    }
    if let Some(io) = error.downcast_ref::<std::io::Error>() {
        return map_io_error(
            code,
            "update configuration",
            std::io::Error::new(io.kind(), io.to_string()),
        );
    }
    if message.contains("parse ")
        || message.contains("must ")
        || message.contains("must be")
        || message.contains("must contain")
        || message.contains("invalid")
        || message.contains("unsupported")
        || message.contains("cannot ")
        || message.contains("exceeds ")
        || message.contains("not a ")
        || message.contains("expected ")
    {
        bad_request(code, message)
    } else {
        eprintln!("vanora: admin configuration update failed: {message}");
        internal_error(code, "Could not update configuration")
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ConfigScope {
    Global,
    Project,
}

impl ConfigScope {
    fn parse(raw: &str) -> Result<Self, AdminError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "global" | "user" | "user-level" => Ok(Self::Global),
            "project" | "workspace" | "project-level" => Ok(Self::Project),
            _ => Err(bad_request(
                "config_scope_invalid",
                format!("Unknown configuration scope {raw:?}; expected global or project"),
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Project => "project",
        }
    }
}

fn string_field<'a>(body: &'a Value, key: &str) -> Result<Option<&'a str>, AdminError> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.as_str())),
        Some(_) => Err(bad_request(
            "request_invalid",
            format!("Field {key:?} must be a string"),
        )),
    }
}

#[derive(Default, Deserialize)]
pub(crate) struct WorkspaceQuery {
    #[serde(default)]
    workspace: Option<String>,
}

#[derive(Default, Deserialize)]
pub(crate) struct PermissionQuery {
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    tool: Option<String>,
    #[serde(default)]
    pattern: Option<String>,
    #[serde(default, rename = "rawRule", alias = "raw_rule", alias = "rule")]
    raw_rule: Option<String>,
}

#[derive(Default, Deserialize)]
pub(crate) struct McpQuery {
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
}

// ============================================================================
// Tools
// ============================================================================

fn tool_entry(
    name: String,
    description: String,
    input_schema: Option<Value>,
    source: &str,
    conditional: bool,
) -> Value {
    let mut value = json!({
        "name": name,
        "description": description,
        "source": source,
        "conditional": conditional,
    });
    if let Some(schema) = input_schema {
        value["inputSchema"] = schema;
    }
    value
}

fn list_tools_sync(workspace: PathBuf, plugins: Arc<PluginManager>) -> Result<Value, AdminError> {
    let workspace_text = path_text(&workspace)?;
    let mut seen = HashSet::new();
    let mut tools = Vec::new();

    let conditional_names: HashSet<&str> = HashSet::from([
        "action_review",
        "agent",
        "browser_use",
        "codemode",
        "create_preview",
        "exit_plan_mode",
        "host_tasks",
        "image_generate",
        "lsp",
        "lsp_diagnostics",
        "request_permissions",
        "session_search",
        "tool_call",
        "tool_search",
        "web_fetch",
        "web_search",
        "workflow",
    ]);

    // `definitions_for_with_plugins` is the runtime's own catalog builder. It
    // includes the conditional `session_search` definition when enabled.
    let definitions = crate::runtime::tools::definitions_for_with_plugins(None, None, true)
        .map_err(|error| internal_error("tools_unavailable", format!("{error:#}")))?;
    for spec in definitions {
        if !seen.insert(spec.name.clone()) {
            continue;
        }
        let conditional = conditional_names.contains(spec.name.as_str());
        tools.push(tool_entry(
            spec.name,
            spec.description,
            Some(spec.input_schema),
            if conditional {
                "conditional"
            } else {
                "builtin"
            },
            conditional,
        ));
    }

    // `host_coordination::definition` is pub(crate), so the host-authorized
    // route can expose the real schema without duplicating it.
    let host_tasks = crate::runtime::tools::host_coordination::definition();
    if seen.insert(host_tasks.name.clone()) {
        tools.push(tool_entry(
            host_tasks.name,
            host_tasks.description,
            Some(host_tasks.input_schema),
            "conditional",
            true,
        ));
    }

    // The browser and desktop definitions are built per session from live
    // controller/config state and are private to the runtime. Describe them
    // here so administration clients still see the conditional catalog entry.
    for (name, description) in [
        (
            crate::protocol::browser_use::TOOL_NAME,
            "Inspect and operate the managed browser started by the user in this local session. Available when a browser controller is attached.",
        ),
        (
            "computer_use",
            "Operate an authorized test desktop or the personal desktop. Available when a desktop is configured for the workspace or user.",
        ),
        (
            "request_permissions",
            "Request directories or proxy destinations for subsequent default sandboxed bash calls without running a command. The owner may grant each resource for this user turn or this session, or deny it.",
        ),
    ] {
        if seen.insert(name.to_owned()) {
            tools.push(tool_entry(
                name.to_owned(),
                description.to_owned(),
                Some(json!({"type": "object"})),
                "conditional",
                true,
            ));
        }
    }

    for plugin_tool in plugins.tools() {
        if !seen.insert(plugin_tool.name.clone()) {
            continue;
        }
        tools.push(tool_entry(
            plugin_tool.name.clone(),
            plugin_tool.description.clone(),
            Some(plugin_tool.parameters.clone()),
            "plugin",
            true,
        ));
    }

    Ok(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "workspace": workspace_text,
        "tools": tools,
    }))
}

/// The MCP configuration of a new session in this workspace.
fn session_mcp_config(
    user_config_dir: &Path,
    workspace: &Path,
    project_trusted: bool,
) -> Result<McpConfig, AdminError> {
    let user_path = user_config_dir.join("mcp.json");
    if project_trusted {
        let project_path = workspace_config_path(workspace, "mcp.json")?;
        McpConfig::load_layers(Some(&user_path), project_path)
    } else {
        McpConfig::load_from_path(&user_path)
    }
    .map_err(|error| bad_request("mcp_config_invalid", format!("{error:#}")))
}

/// List the tools of a workspace. MCP servers follow the rules of a session, so
/// this neither starts nor contacts a project server that nobody approved.
pub(crate) async fn get_tools(
    State(state): State<ServerState>,
    Query(query): Query<WorkspaceQuery>,
    headers: HeaderMap,
) -> Result<Response, AdminError> {
    host_principal(&state, &headers)?;
    let default_workspace = state.sessions.default_workspace().to_path_buf();
    let plugins = state.sessions.plugins().clone();
    let user_config_dir = state.sessions.user_config_dir().to_path_buf();
    let permission_axes = state.sessions.default_permission_axes();
    let trust_store = state.sessions.workspace_trust_store();
    let requested = query.workspace.clone();
    let (mut value, workspace, mcp, permissions) = blocking(move || {
        let workspace = resolve_workspace_argument(&default_workspace, requested.as_deref())?;
        let project_trusted = trust_store
            .status(&workspace)
            .map(|status| status.allows_project_resources())
            .unwrap_or(false);
        let mcp = session_mcp_config(&user_config_dir, &workspace, project_trusted)?;
        // No session starts with rules that cannot be read.
        let permissions = workspace_config_path(&workspace, "permissions.json")
            .ok()
            .and_then(|project_path| {
                let user_path = user_config_dir.join("permissions.json");
                permissions::load_layers(Some(&user_path), &project_path).ok()
            })
            .map(|rules| SessionPermissions::from_axes(permission_axes, rules, false));
        let value = list_tools_sync(workspace.clone(), plugins)?;
        Ok::<_, AdminError>((value, workspace, mcp, permissions))
    })
    .await?;
    let (servers, needing_approval) =
        crate::runtime::servers_started_unasked(mcp, &workspace, permissions.as_ref()).await;
    value["mcpServersNeedingApproval"] = json!(needing_approval);
    if !servers.is_empty() {
        let mut tasks = tokio::task::JoinSet::new();
        for (name, server) in servers {
            let workspace = workspace.clone();
            tasks.spawn(async move {
                (
                    name,
                    crate::runtime::list_server_tools(&server, &workspace).await,
                )
            });
        }
        let mut discovered = Vec::new();
        let mut used = value
            .get("tools")
            .and_then(Value::as_array)
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|tool| tool.get("name").and_then(Value::as_str))
                    .map(str::to_owned)
                    .collect::<HashSet<_>>()
            })
            .unwrap_or_default();
        while let Some(joined) = tasks.join_next().await {
            let Ok((server_name, result)) = joined else {
                continue;
            };
            let Ok(definitions) = result else {
                continue;
            };
            for definition in definitions {
                let Some(raw_name) = definition
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                else {
                    continue;
                };
                let tool_name = crate::runtime::mcp_tool_name(&server_name, raw_name, &mut used);
                let description = definition
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let schema = definition
                    .get("inputSchema")
                    .or_else(|| definition.get("input_schema"))
                    .cloned();
                discovered.push(tool_entry(tool_name, description, schema, "mcp", true));
            }
        }
        discovered.sort_by(|left, right| {
            left.get("name")
                .and_then(Value::as_str)
                .cmp(&right.get("name").and_then(Value::as_str))
        });
        if let Some(tools) = value.get_mut("tools").and_then(Value::as_array_mut) {
            tools.extend(discovered);
        }
    }
    Ok(json_response(value))
}

// ============================================================================
// Permissions
// ============================================================================

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PermissionRuleEntry {
    scope: String,
    action: String,
    raw_rule: String,
    tool: String,
    pattern: Option<String>,
}

fn title_case_tool(tool: &str) -> String {
    let mut characters = tool.chars();
    match characters.next() {
        Some(first) => first.to_ascii_uppercase().to_string() + characters.as_str(),
        None => String::new(),
    }
}

fn describe_rule(matcher: &RuleMatcher) -> (String, Option<String>) {
    match matcher {
        RuleMatcher::Tool(tool) => (tool.clone(), None),
        RuleMatcher::BashPrefix(prefix) => {
            ("Bash".to_owned(), Some(format!("{}:*", prefix.join(" "))))
        }
        RuleMatcher::ProcessStartPrefix(prefix) => (
            "ProcessStart".to_owned(),
            Some(format!("{}:*", prefix.join(" "))),
        ),
        RuleMatcher::Path { tool, pattern, .. } => (title_case_tool(tool), Some(pattern.clone())),
        RuleMatcher::WebSearchQuery { pattern, .. } => {
            ("WebSearch".to_owned(), Some(pattern.clone()))
        }
        RuleMatcher::Mcp { server, tool } => ("Mcp".to_owned(), Some(format!("{server}/{tool}"))),
    }
}

fn collect_permission_rules(
    value: &Value,
    scope: ConfigScope,
) -> Result<Vec<PermissionRuleEntry>, AdminError> {
    let object = value.as_object().ok_or_else(|| {
        bad_request(
            "permissions_invalid",
            "Permission rules must be a JSON object",
        )
    })?;
    let mut entries = Vec::new();
    for action in ["allow", "ask", "deny"] {
        let Some(list) = object.get(action) else {
            continue;
        };
        let list = list.as_array().ok_or_else(|| {
            bad_request(
                "permissions_invalid",
                format!("Permission rule list {action:?} must be an array"),
            )
        })?;
        for item in list {
            let raw = item.as_str().ok_or_else(|| {
                bad_request(
                    "permissions_invalid",
                    format!("Permission rule in {action:?} must be a string"),
                )
            })?;
            let matcher = RuleMatcher::parse(raw)
                .map_err(|error| bad_request("permissions_invalid", format!("{error:#}")))?;
            let (tool, pattern) = describe_rule(&matcher);
            entries.push(PermissionRuleEntry {
                scope: scope.as_str().to_owned(),
                action: action.to_owned(),
                raw_rule: raw.to_owned(),
                tool,
                pattern,
            });
        }
    }
    Ok(entries)
}

fn read_permissions_file(
    path: &Path,
    scope: ConfigScope,
) -> Result<(Value, Vec<PermissionRuleEntry>), AdminError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((json!({}), Vec::new()));
        }
        Err(error) => {
            return Err(map_io_error(
                "permissions_invalid",
                "read permission rules",
                error,
            ));
        }
    };
    let value: Value = if text.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(&text).map_err(|error| {
            bad_request(
                "permissions_invalid",
                format!("Parse permission rules {}: {error}", path.display()),
            )
        })?
    };
    let rules = PermissionRules::from_value(&value)
        .map_err(|error| bad_request("permissions_invalid", format!("{error:#}")))?;
    if scope == ConfigScope::Project && !rules.allow_rules().is_empty() {
        return Err(bad_request(
            "permissions_invalid",
            "Project permission rules cannot grant allow rules; move them to the global permission file",
        ));
    }
    let entries = collect_permission_rules(&value, scope)?;
    Ok((value, entries))
}

fn permission_scope_path(
    user_config_dir: &Path,
    workspace: &Path,
    scope: ConfigScope,
) -> Result<PathBuf, AdminError> {
    match scope {
        ConfigScope::Global => Ok(user_config_dir.join("permissions.json")),
        ConfigScope::Project => workspace_config_path(workspace, "permissions.json"),
    }
}

fn parse_action(raw: &str) -> Result<&'static str, AdminError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "allow" => Ok("allow"),
        "ask" => Ok("ask"),
        "deny" => Ok("deny"),
        _ => Err(bad_request(
            "permission_action_invalid",
            format!("Unknown permission action {raw:?}; expected allow, ask, or deny"),
        )),
    }
}

fn permission_request_fields(
    body: Option<&Value>,
    query: &PermissionQuery,
) -> Result<PermissionRequestFields, AdminError> {
    if let Some(body) = body
        && !body.is_object()
    {
        return Err(bad_request(
            "request_invalid",
            "The request body must be a JSON object",
        ));
    }
    let body_str = |key: &str| -> Result<Option<String>, AdminError> {
        body.map(|body| string_field(body, key))
            .transpose()
            .map(Option::flatten)
            .map(|value| value.map(str::to_owned))
    };
    let scope = body_str("scope")?.or_else(|| query.scope.clone());
    let action = body_str("action")?.or_else(|| query.action.clone());
    let tool = body_str("tool")?.or_else(|| query.tool.clone());
    let pattern = body_str("pattern")?.or_else(|| query.pattern.clone());
    let raw_rule = body_str("rawRule")?
        .or(body_str("raw_rule")?)
        .or(body_str("rule")?)
        .or_else(|| query.raw_rule.clone());
    let workspace = body_str("workspace")?.or_else(|| query.workspace.clone());
    Ok(PermissionRequestFields {
        scope: scope.unwrap_or_else(|| "global".to_owned()),
        action,
        tool,
        pattern,
        raw_rule,
        workspace,
    })
}

struct PermissionRequestFields {
    scope: String,
    action: Option<String>,
    tool: Option<String>,
    pattern: Option<String>,
    raw_rule: Option<String>,
    workspace: Option<String>,
}

fn permission_raw_rule(
    fields: &PermissionRequestFields,
) -> Result<(String, RuleMatcher), AdminError> {
    let raw = if let Some(raw) = fields
        .raw_rule
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
    {
        raw.to_owned()
    } else {
        let tool = fields
            .tool
            .as_deref()
            .map(str::trim)
            .filter(|tool| !tool.is_empty())
            .ok_or_else(|| {
                bad_request(
                    "permission_rule_invalid",
                    "Provide a rawRule or a non-empty tool name",
                )
            })?;
        match fields
            .pattern
            .as_deref()
            .map(str::trim)
            .filter(|pattern| !pattern.is_empty())
        {
            Some(pattern) if !tool.contains('(') => format!("{tool}({pattern})"),
            _ => tool.to_owned(),
        }
    };
    let matcher = RuleMatcher::parse(&raw)
        .map_err(|error| bad_request("permission_rule_invalid", format!("{error:#}")))?;
    Ok((raw, matcher))
}

fn rule_matches(existing: &str, raw: &str, canonical: &str) -> bool {
    existing.trim() == raw
        || RuleMatcher::parse(existing)
            .ok()
            .is_some_and(|matcher| matcher.to_string() == canonical)
}

fn permission_rule_response(
    scope: ConfigScope,
    action: &str,
    raw: &str,
    matcher: &RuleMatcher,
) -> Value {
    let (tool, pattern) = describe_rule(matcher);
    let entry = PermissionRuleEntry {
        scope: scope.as_str().to_owned(),
        action: action.to_owned(),
        raw_rule: raw.to_owned(),
        tool,
        pattern,
    };
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "scope": entry.scope,
        "action": entry.action,
        "rawRule": entry.raw_rule,
        "tool": entry.tool,
        "pattern": entry.pattern,
        "rule": entry,
    })
}

pub(crate) async fn get_permissions(
    State(state): State<ServerState>,
    Query(query): Query<WorkspaceQuery>,
    headers: HeaderMap,
) -> Result<Response, AdminError> {
    host_principal(&state, &headers)?;
    let default_workspace = state.sessions.default_workspace().to_path_buf();
    let user_config_dir = state.sessions.user_config_dir().to_path_buf();
    let requested = query.workspace.clone();
    let value = blocking(move || {
        let workspace = resolve_workspace_argument(&default_workspace, requested.as_deref())?;
        let global_path = user_config_dir.join("permissions.json");
        let project_path = workspace_config_path(&workspace, "permissions.json")?;
        let (_, global) = read_permissions_file(&global_path, ConfigScope::Global)?;
        // The home folder as a workspace has no project file. What is there is
        // the user's own.
        let project = if crate::runtime::permissions::is_same_file(&global_path, &project_path) {
            Vec::new()
        } else {
            read_permissions_file(&project_path, ConfigScope::Project)?.1
        };
        let mut all = global.clone();
        all.extend(project.clone());
        let presets = crate::runtime::permissions::PermissionPreset::ALL
            .into_iter()
            .map(|preset| {
                json!({
                    "id": preset.as_str(),
                    "axes": crate::runtime::session_rpc::permissions::rpc_permission_settings(
                        preset.axes(),
                    ),
                })
            })
            .collect::<Vec<_>>();
        Ok(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "workspace": path_text(&workspace)?,
            "global": global,
            "project": project,
            "rules": all,
            "presets": presets,
        }))
    })
    .await?;
    Ok(json_response(value))
}

pub(crate) async fn add_permission(
    State(state): State<ServerState>,
    Query(query): Query<PermissionQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, AdminError> {
    owner_principal(&state, &headers)?;
    let body = parse_json_body(&body)?;
    let fields = permission_request_fields(Some(&body), &query)?;
    let default_workspace = state.sessions.default_workspace().to_path_buf();
    let user_config_dir = state.sessions.user_config_dir().to_path_buf();
    let value = blocking(move || {
        let scope = ConfigScope::parse(&fields.scope)?;
        let workspace = resolve_workspace_argument(&default_workspace, fields.workspace.as_deref())?;
        if scope == ConfigScope::Project && fields.action.as_deref().is_some_and(|action| parse_action(action).ok() == Some("allow")) {
            return Err(bad_request(
                "permission_rule_invalid",
                "Project permission rules cannot grant allow rules; move them to the global permission file",
            ));
        }
        let action = fields
            .action
            .as_deref()
            .ok_or_else(|| bad_request("permission_action_invalid", "An action is required"))?;
        let action = parse_action(action)?;
        if scope == ConfigScope::Project && action == "allow" {
            return Err(bad_request(
                "permission_rule_invalid",
                "Project permission rules cannot grant allow rules; move them to the global permission file",
            ));
        }
        let (raw, matcher) = permission_raw_rule(&fields)?;
        let canonical = matcher.to_string();
        let path = permission_scope_path(&user_config_dir, &workspace, scope)?;
        let _ = read_permissions_file(&path, scope)?;
        let raw_for_edit = raw.clone();
        let canonical_for_edit = canonical.clone();
        let added = edit_settings_value_at(&path, action, |current| -> anyhow::Result<bool> {
            let mut list = match current.as_ref() {
                None => Vec::new(),
                Some(Value::Array(items)) => items
                    .iter()
                    .map(|item| {
                        item.as_str()
                            .map(str::to_owned)
                            .ok_or_else(|| anyhow::anyhow!("permission rule list must contain strings"))
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?,
                Some(_) => anyhow::bail!("permission rule list must be an array"),
            };
            if list.iter().any(|existing| rule_matches(existing, &raw_for_edit, &canonical_for_edit)) {
                return Ok(false);
            }
            list.push(raw_for_edit.clone());
            *current = Some(Value::Array(list.into_iter().map(Value::String).collect()));
            Ok(true)
        })
        .map_err(|error| map_config_edit_error("permissions_invalid", error))?;
        let mut response = permission_rule_response(scope, action, &raw, &matcher);
        response["added"] = json!(added);
        response["workspace"] = json!(path_text(&workspace)?);
        Ok(response)
    })
    .await?;
    Ok(json_response(value))
}

pub(crate) async fn delete_permission(
    State(state): State<ServerState>,
    Query(query): Query<PermissionQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, AdminError> {
    owner_principal(&state, &headers)?;
    let body = parse_optional_json_body(&body)?;
    let fields = permission_request_fields(body.as_ref(), &query)?;
    let default_workspace = state.sessions.default_workspace().to_path_buf();
    let user_config_dir = state.sessions.user_config_dir().to_path_buf();
    let value = blocking(move || {
        let scope = ConfigScope::parse(&fields.scope)?;
        let workspace =
            resolve_workspace_argument(&default_workspace, fields.workspace.as_deref())?;
        let (raw, matcher) = permission_raw_rule(&fields)?;
        let canonical = matcher.to_string();
        let path = permission_scope_path(&user_config_dir, &workspace, scope)?;
        let (document, _) = read_permissions_file(&path, scope)?;
        let action = match fields.action.as_deref() {
            Some(action) => parse_action(action)?,
            None => {
                let object = document.as_object().cloned().unwrap_or_default();
                let mut found = None;
                for candidate in ["allow", "ask", "deny"] {
                    if let Some(Value::Array(items)) = object.get(candidate)
                        && items
                            .iter()
                            .filter_map(Value::as_str)
                            .any(|existing| rule_matches(existing, &raw, &canonical))
                    {
                        found = Some(candidate);
                        break;
                    }
                }
                found.ok_or_else(|| {
                    not_found(
                        "permission_rule_not_found",
                        format!("Permission rule {raw:?} was not found"),
                    )
                })?
            }
        };
        let raw_for_edit = raw.clone();
        let canonical_for_edit = canonical.clone();
        let removed = edit_settings_value_at(&path, action, |current| -> anyhow::Result<bool> {
            let mut list = match current.as_ref() {
                None => return Ok(false),
                Some(Value::Array(items)) => items
                    .iter()
                    .map(|item| {
                        item.as_str().map(str::to_owned).ok_or_else(|| {
                            anyhow::anyhow!("permission rule list must contain strings")
                        })
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?,
                Some(_) => anyhow::bail!("permission rule list must be an array"),
            };
            let before = list.len();
            list.retain(|existing| !rule_matches(existing, &raw_for_edit, &canonical_for_edit));
            if list.len() == before {
                return Ok(false);
            }
            *current = if list.is_empty() {
                None
            } else {
                Some(Value::Array(list.into_iter().map(Value::String).collect()))
            };
            Ok(true)
        })
        .map_err(|error| map_config_edit_error("permissions_invalid", error))?;
        if !removed {
            return Err(not_found(
                "permission_rule_not_found",
                format!("Permission rule {raw:?} was not found"),
            ));
        }
        let mut response = permission_rule_response(scope, action, &raw, &matcher);
        response["deleted"] = json!(true);
        response["workspace"] = json!(path_text(&workspace)?);
        Ok(response)
    })
    .await?;
    Ok(json_response(value))
}

// ============================================================================
// MCP servers
// ============================================================================

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[allow(dead_code)]
struct ProjectMcpOverride {
    enabled: Option<bool>,
    exposure: Option<McpToolExposure>,
    tool_exposure: Option<IndexMap<String, McpToolExposure>>,
}

fn validate_mcp_name(name: &str) -> Result<(), AdminError> {
    if name.is_empty()
        || !name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "_-".contains(character))
    {
        return Err(bad_request(
            "mcp_server_name_invalid",
            "MCP server name must use only ASCII letters, digits, '_' or '-'",
        ));
    }
    Ok(())
}

fn validate_mcp_server_config(server: &McpServerConfig) -> Result<(), String> {
    if let Some(seconds) = server.timeout {
        if !seconds.is_finite() || seconds <= 0.0 {
            return Err(
                "MCP server timeout must be a positive finite number of seconds".to_owned(),
            );
        }
        if std::time::Duration::try_from_secs_f64(seconds).is_err() {
            return Err("MCP server timeout is outside the supported range".to_owned());
        }
    }
    if let Some(version) = server.protocol.as_deref()
        && !matches!(version, "auto" | "2026-07-28")
    {
        return Err(format!("unsupported MCP protocol {version:?}"));
    }
    let transport_type = server.transport_type.as_deref();
    let is_http =
        server.url.is_some() || matches!(transport_type, Some("http" | "streamable-http"));
    if is_http {
        if transport_type == Some("stdio") {
            return Err("type \"stdio\" cannot be combined with a URL".to_owned());
        }
        if server.command.is_some() {
            return Err("HTTP MCP server cannot also configure a command".to_owned());
        }
        if !server.args.is_empty() || !server.env.is_empty() || server.cwd.is_some() {
            return Err("args, env, and cwd are only valid for stdio MCP servers".to_owned());
        }
        if let Some(oauth) = &server.oauth
            && !oauth.is_null()
        {
            return Err(
                "MCP OAuth client flow is not implemented; configure static HTTP headers if supported by the server"
                    .to_owned(),
            );
        }
        let url = server
            .url
            .as_deref()
            .ok_or_else(|| "HTTP MCP server needs a URL".to_owned())?;
        let url = reqwest::Url::parse(url).map_err(|error| {
            format!("MCP server URL must be a valid http or https URL: {error}")
        })?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err("MCP server URL must use http or https".to_owned());
        }
        if let Some(auth) = &server.auth {
            if auth.provider.trim().is_empty() {
                return Err("auth.provider must name a provider".to_owned());
            }
            if url.scheme() != "https"
                && !matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
            {
                return Err(
                    "auth.provider requires an https URL, or http on localhost, 127.0.0.1, or [::1]"
                        .to_owned(),
                );
            }
        }
        if transport_type.is_some_and(|kind| !matches!(kind, "http" | "streamable-http")) {
            return Err(format!(
                "unsupported HTTP MCP transport type {transport_type:?}"
            ));
        }
        return Ok(());
    }
    if let Some(kind) = transport_type
        && kind != "stdio"
    {
        if kind == "sse" {
            return Err("legacy SSE transport is not supported; use Streamable HTTP".to_owned());
        }
        return Err(format!("unsupported MCP transport type {kind:?}"));
    }
    if !server.headers.is_empty() {
        return Err("headers are only valid for HTTP MCP servers".to_owned());
    }
    if server.auth.is_some() {
        return Err("auth.provider is only valid for HTTP MCP servers".to_owned());
    }
    if server.oauth.as_ref().is_some_and(|oauth| !oauth.is_null()) {
        return Err("OAuth configuration is only valid for HTTP MCP servers".to_owned());
    }
    let command = server
        .command
        .as_deref()
        .ok_or_else(|| "needs either a command or an HTTP URL".to_owned())?;
    if command.trim().is_empty() {
        return Err("command cannot be empty".to_owned());
    }
    Ok(())
}

fn validate_mcp_server_entry(
    name: &str,
    value: &Value,
    scope: ConfigScope,
) -> Result<bool, AdminError> {
    validate_mcp_name(name)?;
    let object = value.as_object().ok_or_else(|| {
        bad_request(
            "mcp_server_invalid",
            "MCP server configuration must be a JSON object",
        )
    })?;
    if scope == ConfigScope::Project {
        if object.contains_key("auth") {
            return Err(bad_request(
                "mcp_server_invalid",
                "project MCP entries cannot configure credentials with `auth`; configure credentials in the global MCP file",
            ));
        }
        let has_transport = object.contains_key("command")
            || object.contains_key("url")
            || object.contains_key("type");
        if !has_transport {
            let _: ProjectMcpOverride = serde_json::from_value(value.clone()).map_err(|error| {
                bad_request(
                    "mcp_server_invalid",
                    format!(
                        "project overrides may only set enabled, exposure, or toolExposure: {error}"
                    ),
                )
            })?;
            return Ok(false);
        }
    }
    let server: McpServerConfig = serde_json::from_value(value.clone()).map_err(|error| {
        bad_request(
            "mcp_server_invalid",
            format!("invalid MCP server {name:?}: {error}"),
        )
    })?;
    validate_mcp_server_config(&server).map_err(|message| {
        bad_request(
            "mcp_server_invalid",
            format!("invalid MCP server {name:?}: {message}"),
        )
    })?;
    Ok(true)
}

fn is_defined_mcp_entry(value: &Value) -> bool {
    value.as_object().is_some_and(|object| {
        object.contains_key("command") || object.contains_key("url") || object.contains_key("type")
    })
}

fn mcp_namespace(name: &str) -> String {
    name.replace('-', "_")
}

fn read_mcp_file(path: &Path) -> Result<Map<String, Value>, AdminError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(error) => {
            return Err(map_io_error(
                "mcp_config_invalid",
                "read MCP configuration",
                error,
            ));
        }
    };
    // Reuse the runtime parser for file-level validation (JSON syntax, object
    // shape, BOM handling, and mcpServers object type).
    McpConfig::load_from_path(path)
        .map_err(|error| bad_request("mcp_config_invalid", format!("{error:#}")))?;
    let body = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let value: Value = serde_json::from_str(body).map_err(|error| {
        bad_request(
            "mcp_config_invalid",
            format!("Parse MCP configuration {}: {error}", path.display()),
        )
    })?;
    let object = value.as_object().ok_or_else(|| {
        bad_request(
            "mcp_config_invalid",
            format!("MCP configuration {} must be a JSON object", path.display()),
        )
    })?;
    match object.get("mcpServers") {
        None => Ok(Map::new()),
        Some(Value::Object(servers)) => Ok(servers.clone()),
        Some(_) => Err(bad_request(
            "mcp_config_invalid",
            format!(
                "MCP configuration {} field `mcpServers` must be a JSON object",
                path.display()
            ),
        )),
    }
}

fn update_mcp_file(
    path: &Path,
    name: &str,
    replacement: Option<Value>,
) -> Result<Map<String, Value>, AdminError> {
    edit_settings_value_at(
        path,
        "mcpServers",
        |current| -> anyhow::Result<Map<String, Value>> {
            let mut servers = match current.take() {
                Some(Value::Object(servers)) => servers,
                Some(_) => anyhow::bail!("MCP configuration mcpServers must be a JSON object"),
                None => Map::new(),
            };
            match replacement {
                Some(value) => {
                    servers.insert(name.to_owned(), value);
                }
                None => {
                    if servers.shift_remove(name).is_none() {
                        anyhow::bail!("mcp_server_not_found: MCP server {name:?} was not found");
                    }
                }
            }
            let updated = servers.clone();
            *current = if updated.is_empty() {
                None
            } else {
                Some(Value::Object(updated))
            };
            Ok(servers)
        },
    )
    .map_err(|error| map_config_edit_error("mcp_config_invalid", error))
}

fn is_sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    [
        "token",
        "secret",
        "password",
        "passwd",
        "api_key",
        "apikey",
        "authorization",
        "credential",
        "signature",
        "sig",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
        || lower == "key"
}

fn redact_url(raw: &str) -> String {
    if let Ok(mut url) = reqwest::Url::parse(raw) {
        if !url.username().is_empty() || url.password().is_some() {
            let _ = url.set_username("");
            let _ = url.set_password(None);
        }
        if url.query().is_some() {
            let mut changed = false;
            let pairs = url
                .query_pairs()
                .map(|(key, value)| {
                    if is_sensitive_key(&key) {
                        changed = true;
                        (key.into_owned(), REDACTED_IN_URL.to_owned())
                    } else {
                        (key.into_owned(), value.into_owned())
                    }
                })
                .collect::<Vec<_>>();
            if changed {
                url.query_pairs_mut().clear().extend_pairs(pairs);
            }
        }
        return url.to_string();
    }
    if let Some((scheme, rest)) = raw.split_once("://") {
        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if let Some((_, host)) = authority.rsplit_once('@') {
            return format!("{scheme}://{host}{}", &rest[authority_end..]);
        }
    }
    raw.to_owned()
}

fn redact_mcp_string_map(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, value) in map {
                let redacted = match value {
                    Value::String(text) if text.is_empty() => Value::String(String::new()),
                    _ => Value::String(REDACTED.to_owned()),
                };
                out.insert(key.clone(), redacted);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn redact_mcp_config(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, value) in map {
                let redacted = match key.as_str() {
                    "env" | "headers" => redact_mcp_string_map(value),
                    "url" => match value.as_str() {
                        Some(url) => Value::String(redact_url(url)),
                        None => value.clone(),
                    },
                    "oauth" if !value.is_null() => Value::String(REDACTED.to_owned()),
                    _ => value.clone(),
                };
                out.insert(key.clone(), redacted);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn redact_mcp_servers(servers: &Map<String, Value>) -> Map<String, Value> {
    servers
        .iter()
        .map(|(name, value)| (name.clone(), redact_mcp_config(value)))
        .collect()
}

/// Whether an edit sends the requests of a server to another scheme, host or
/// port. An address that cannot be read counts as another one.
fn moves_mcp_server(incoming: &Map<String, Value>, existing: &Map<String, Value>) -> bool {
    let origin = |server: &Map<String, Value>| {
        let url = server.get("url")?.as_str()?;
        Some(reqwest::Url::parse(url).ok().map(|url| url.origin()))
    };
    match (origin(incoming), origin(existing)) {
        (Some(new), Some(old)) => new.is_none() || new != old,
        _ => false,
    }
}

fn header_for_another_host(name: &str) -> AdminError {
    bad_request(
        "mcp_server_invalid",
        format!(
            "The MCP server address now points to another host. Enter the value of header {name:?} again, so that the stored one is not sent there"
        ),
    )
}

/// Put hidden query values back into an address that a client edited.
///
/// A mark stands for the stored value of the same parameter, and the rest of
/// the address counts as it was sent. A client that leaves the address alone
/// may send the bare mark for all of it.
fn restore_redacted_url(incoming: &str, stored: Option<&str>) -> Result<String, AdminError> {
    let parameters = |url: &reqwest::Url| {
        url.query()
            .unwrap_or_default()
            .split('&')
            .map(|raw| {
                let (name, value) = url::form_urlencoded::parse(raw.as_bytes())
                    .next()
                    .unwrap_or_default();
                (raw.to_owned(), name.into_owned(), value.into_owned())
            })
            .collect::<Vec<_>>()
    };
    if incoming == REDACTED_IN_URL
        && let Some(stored) = stored
    {
        return Ok(stored.to_owned());
    }
    let Ok(mut url) = reqwest::Url::parse(incoming) else {
        // The validation that follows says what is wrong with it.
        return Ok(incoming.to_owned());
    };
    let sent = parameters(&url);
    let Some((_, hidden, _)) = sent
        .iter()
        .find(|(_, _, value)| value.contains(REDACTED_IN_URL))
    else {
        return Ok(incoming.to_owned());
    };
    let Some(stored) = stored
        .and_then(|stored| reqwest::Url::parse(stored).ok())
        .filter(|stored| stored.origin() == url.origin())
    else {
        return Err(bad_request(
            "mcp_server_invalid",
            format!(
                "The MCP server address now points to another host. Enter the value of {hidden:?} in it again, so that the stored one is not sent there"
            ),
        ));
    };
    let kept = parameters(&stored);
    let mut query = Vec::with_capacity(sent.len());
    for (index, (raw, name, value)) in sent.iter().enumerate() {
        if !value.contains(REDACTED_IN_URL) {
            query.push(raw.as_str());
            continue;
        }
        let same_name = |parameter: &&(String, String, String)| parameter.1 == *name;
        let candidates = kept.iter().filter(same_name).collect::<Vec<_>>();
        if value != REDACTED_IN_URL || candidates.len() != sent.iter().filter(same_name).count() {
            return Err(bad_request(
                "mcp_server_invalid",
                format!(
                    "It is not clear which stored value {REDACTED_IN_URL} stands for in the MCP server address. Enter the value of {name:?} again"
                ),
            ));
        }
        let position = sent[..index].iter().filter(same_name).count();
        query.push(candidates[position].0.as_str());
    }
    url.set_query(Some(&query.join("&")));
    Ok(url.to_string())
}

fn restore_redacted_mcp_fields(incoming: &mut Value, existing: &Value) -> Result<(), AdminError> {
    let (Some(incoming), Some(existing)) = (incoming.as_object_mut(), existing.as_object()) else {
        return Ok(());
    };
    if let Some(url) = incoming.get("url").and_then(Value::as_str) {
        let url = restore_redacted_url(url, existing.get("url").and_then(Value::as_str))?;
        incoming.insert("url".to_owned(), Value::String(url));
    }
    let moves = moves_mcp_server(incoming, existing);
    for field in ["env", "headers"] {
        let (Some(Value::Object(incoming_map)), Some(Value::Object(existing_map))) =
            (incoming.get_mut(field), existing.get(field))
        else {
            continue;
        };
        for (key, value) in incoming_map.iter_mut() {
            if value.as_str() == Some(REDACTED)
                && let Some(previous) = existing_map.get(key)
            {
                if moves && field == "headers" {
                    return Err(header_for_another_host(key));
                }
                *value = previous.clone();
            }
        }
    }
    Ok(())
}

fn extract_mcp_upsert(
    body: &Value,
    query: &McpQuery,
) -> Result<(String, ConfigScope, Option<String>, Value), AdminError> {
    let object = body
        .as_object()
        .ok_or_else(|| bad_request("request_invalid", "The request body must be a JSON object"))?;
    let scope_raw = string_field(body, "scope")?
        .map(str::to_owned)
        .or_else(|| query.scope.clone())
        .unwrap_or_else(|| "global".to_owned());
    let scope = ConfigScope::parse(&scope_raw)?;
    let workspace = string_field(body, "workspace")?
        .map(str::to_owned)
        .or_else(|| query.workspace.clone());
    let nested = object.get("server").or_else(|| object.get("config"));
    let (name, config) = if let Some(nested) = nested {
        let nested_object = nested.as_object().ok_or_else(|| {
            bad_request(
                "mcp_server_config_required",
                "The MCP server configuration must be a JSON object",
            )
        })?;
        let name = string_field(body, "name")?
            .or_else(|| string_field(body, "id").ok().flatten())
            .or_else(|| nested_object.get("name").and_then(Value::as_str))
            .ok_or_else(|| {
                bad_request("mcp_server_name_invalid", "An MCP server name is required")
            })?
            .to_owned();
        let mut config = Value::Object(nested_object.clone());
        if let Some(map) = config.as_object_mut() {
            for key in [
                "name",
                "id",
                "scope",
                "workspace",
                "original",
                "expectedOriginal",
                "providerId",
            ] {
                map.remove(key);
            }
        }
        (name, config)
    } else {
        let name = string_field(body, "name")?
            .or_else(|| string_field(body, "id").ok().flatten())
            .ok_or_else(|| {
                bad_request("mcp_server_name_invalid", "An MCP server name is required")
            })?
            .to_owned();
        let mut config = Value::Object(object.clone());
        if let Some(map) = config.as_object_mut() {
            for key in [
                "name",
                "id",
                "scope",
                "workspace",
                "original",
                "expectedOriginal",
                "providerId",
            ] {
                map.remove(key);
            }
        }
        (name, config)
    };
    if config.as_object().is_none_or(Map::is_empty) {
        return Err(bad_request(
            "mcp_server_config_required",
            "MCP server configuration cannot be empty",
        ));
    }
    validate_mcp_name(&name)?;
    Ok((name, scope, workspace, config))
}

fn merge_mcp_config(
    method: &Method,
    existing: Option<&Value>,
    incoming: Value,
) -> Result<Value, AdminError> {
    let mut incoming = incoming;
    if let Some(existing) = existing {
        restore_redacted_mcp_fields(&mut incoming, existing)?;
    }
    if method == Method::PATCH
        && let Some(existing) = existing.and_then(Value::as_object)
        && let Some(incoming) = incoming.as_object()
    {
        // A change keeps the headers that it does not name.
        let kept_header = existing
            .get("headers")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(Map::keys)
            .find(|name| match incoming.get("headers") {
                Some(Value::Object(headers)) => !headers.contains_key(name.as_str()),
                Some(_) => false,
                None => true,
            });
        if let Some(name) = kept_header
            && moves_mcp_server(incoming, existing)
        {
            return Err(header_for_another_host(name));
        }
        let mut merged = existing.clone();
        for (key, value) in incoming {
            if matches!(key.as_str(), "env" | "headers") && value.is_object() {
                let target = merged
                    .entry(key.clone())
                    .or_insert_with(|| Value::Object(Map::new()));
                if !target.is_object() {
                    *target = Value::Object(Map::new());
                }
                if let (Some(target), Some(source)) = (target.as_object_mut(), value.as_object()) {
                    for (inner_key, inner_value) in source {
                        target.insert(inner_key.clone(), inner_value.clone());
                    }
                }
            } else if value.is_null() {
                merged.remove(key);
            } else {
                merged.insert(key.clone(), value.clone());
            }
        }
        return Ok(Value::Object(merged));
    }
    Ok(incoming)
}

fn check_mcp_project_conflict(
    name: &str,
    value: &Value,
    global: &Map<String, Value>,
    project: &Map<String, Value>,
) -> Result<(), AdminError> {
    if !is_defined_mcp_entry(value) {
        return Ok(());
    }
    let namespace = mcp_namespace(name);
    let conflicts = |other: &str| other != name && mcp_namespace(other) == namespace;
    if let Some(other) = global.keys().find(|other| conflicts(other)) {
        return Err(bad_request(
            "mcp_server_conflict",
            format!("MCP server {name:?} conflicts with {other:?} after tool-name normalization"),
        ));
    }
    if let Some(other) = project.iter().find_map(|(other, value)| {
        (conflicts(other) && is_defined_mcp_entry(value)).then_some(other)
    }) {
        return Err(bad_request(
            "mcp_server_conflict",
            format!("MCP server {name:?} conflicts with {other:?} after tool-name normalization"),
        ));
    }
    Ok(())
}

pub(crate) async fn test_mcp(
    State(state): State<ServerState>,
    Query(query): Query<McpQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, AdminError> {
    owner_principal(&state, &headers)?;
    let body = parse_json_body(&body)?;
    let name = string_field(&body, "name")?
        .map(str::to_owned)
        .or_else(|| string_field(&body, "id").ok().flatten().map(str::to_owned))
        .ok_or_else(|| bad_request("mcp_server_name_invalid", "An MCP server name is required"))?;
    validate_mcp_name(&name)?;
    let scope_raw = string_field(&body, "scope")?
        .map(str::to_owned)
        .or_else(|| query.scope.clone())
        .unwrap_or_else(|| "global".to_owned());
    let scope = ConfigScope::parse(&scope_raw)?;
    let workspace_arg = string_field(&body, "workspace")?
        .map(str::to_owned)
        .or_else(|| query.workspace.clone());
    let inline_server = body.get("server").or_else(|| body.get("config")).cloned();
    let default_workspace = state.sessions.default_workspace().to_path_buf();
    let user_config_dir = state.sessions.user_config_dir().to_path_buf();
    let trust_store = state.sessions.workspace_trust_store();
    let name_for_lookup = name.clone();
    let (workspace, server) = blocking(move || {
        let workspace = resolve_workspace_argument(&default_workspace, workspace_arg.as_deref())?;
        let trust = trust_store
            .status(&workspace)
            .map_err(|error| bad_request("workspace_path_invalid", format!("{error:#}")))?;
        if scope == ConfigScope::Project && !trust.allows_project_resources() {
            return Err(AdminError::new(
                StatusCode::FORBIDDEN,
                "mcp_test_needs_authorization",
                "Trust this workspace and allow project MCP resources before testing the server",
            ));
        }
        let strip_entry_fields = |entry: &mut Value| {
            if let Some(object) = entry.as_object_mut() {
                for key in [
                    "name",
                    "id",
                    "scope",
                    "workspace",
                    "original",
                    "expectedOriginal",
                ] {
                    object.remove(key);
                }
            }
        };
        let (value, defined) = if let Some(inline) = inline_server {
            let defined = validate_mcp_server_entry(&name_for_lookup, &inline, scope)?;
            let value = if scope == ConfigScope::Project && !defined {
                let global = read_mcp_file(&user_config_dir.join("mcp.json"))?;
                merge_mcp_config(&Method::PATCH, global.get(&name_for_lookup), inline)?
            } else {
                inline
            };
            (value, defined)
        } else {
            let global = read_mcp_file(&user_config_dir.join("mcp.json"))?;
            let (entry, defined) = match scope {
                ConfigScope::Global => {
                    let mut entry = global.get(&name_for_lookup).cloned().ok_or_else(|| {
                        not_found(
                            "mcp_server_not_found",
                            format!(
                                "MCP server {name_for_lookup:?} was not found in the {} configuration",
                                scope.as_str()
                            ),
                        )
                    })?;
                    strip_entry_fields(&mut entry);
                    let defined = validate_mcp_server_entry(&name_for_lookup, &entry, scope)?;
                    (entry, defined)
                }
                ConfigScope::Project => {
                    let project_path = workspace_config_path(&workspace, "mcp.json")?;
                    let project = read_mcp_file(&project_path)?;
                    let mut raw_entry =
                        project.get(&name_for_lookup).cloned().ok_or_else(|| {
                            not_found(
                                "mcp_server_not_found",
                                format!(
                                    "MCP server {name_for_lookup:?} was not found in the {} configuration",
                                    scope.as_str()
                                ),
                            )
                        })?;
                    strip_entry_fields(&mut raw_entry);
                    let defined =
                        validate_mcp_server_entry(&name_for_lookup, &raw_entry, scope)?;
                    let entry = if defined {
                        // A project-defined server replaces the global entry
                        // instead of merging transport and credentials into it.
                        raw_entry
                    } else {
                        // Project overrides inherit transport and credentials
                        // from the global entry, matching runtime loading.
                        merge_mcp_config(&Method::PATCH, global.get(&name_for_lookup), raw_entry)?
                    };
                    (entry, defined)
                }
            };
            (entry, defined)
        };
        if scope == ConfigScope::Project && !defined {
            // A project override inherits the global server definition, so
            // validate the effective server without project-entry-only
            // restrictions such as rejecting an inherited `auth` block.
            validate_mcp_server_entry(&name_for_lookup, &value, ConfigScope::Global)?;
        }
        let mut server: McpServerConfig = serde_json::from_value(value).map_err(|error| {
            bad_request(
                "mcp_server_invalid",
                format!("invalid MCP server {name_for_lookup:?}: {error}"),
            )
        })?;
        server.from_project = scope == ConfigScope::Project && defined;
        validate_mcp_server_config(&server).map_err(|message| {
            bad_request(
                "mcp_server_invalid",
                format!("invalid MCP server {name_for_lookup:?}: {message}"),
            )
        })?;
        Ok((workspace, server))
    })
    .await?;
    let result = crate::runtime::test_server_connection(&server, &workspace)
        .await
        .map_err(|error| {
            internal_error("mcp_test_failed", format!("MCP test failed: {error:#}"))
        })?;
    let mut value = result;
    if let Some(object) = value.as_object_mut() {
        object.insert("protocolVersion".to_owned(), json!(PROTOCOL_VERSION));
        object.insert("name".to_owned(), json!(name));
        object.insert("scope".to_owned(), json!(scope.as_str()));
        object.insert("workspace".to_owned(), json!(path_text(&workspace)?));
    }
    Ok(json_response(value))
}

pub(crate) async fn get_mcp(
    State(state): State<ServerState>,
    Query(query): Query<McpQuery>,
    headers: HeaderMap,
) -> Result<Response, AdminError> {
    host_principal(&state, &headers)?;
    let default_workspace = state.sessions.default_workspace().to_path_buf();
    let user_config_dir = state.sessions.user_config_dir().to_path_buf();
    let requested = query.workspace.clone();
    let value = blocking(move || {
        let workspace = resolve_workspace_argument(&default_workspace, requested.as_deref())?;
        let global_path = user_config_dir.join("mcp.json");
        let project_path = workspace_config_path(&workspace, "mcp.json")?;
        let global = read_mcp_file(&global_path)?;
        let project = read_mcp_file(&project_path)?;
        let global_redacted = redact_mcp_servers(&global);
        let project_redacted = redact_mcp_servers(&project);
        let mut servers = Vec::new();
        for (scope, map) in [("global", &global_redacted), ("project", &project_redacted)] {
            for (name, config) in map {
                let mut item = config.as_object().cloned().unwrap_or_default();
                item.insert("name".to_owned(), json!(name));
                item.insert("scope".to_owned(), json!(scope));
                servers.push(Value::Object(item));
            }
        }
        Ok(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "workspace": path_text(&workspace)?,
            "global": global_redacted,
            "project": project_redacted,
            "servers": servers,
            "redacted": true,
        }))
    })
    .await?;
    Ok(json_response(value))
}

pub(crate) async fn upsert_mcp(
    State(state): State<ServerState>,
    Query(query): Query<McpQuery>,
    headers: HeaderMap,
    method: Method,
    body: Bytes,
) -> Result<Response, AdminError> {
    owner_principal(&state, &headers)?;
    let body = parse_json_body(&body)?;
    let (name, scope, workspace_arg, incoming) = extract_mcp_upsert(&body, &query)?;
    let default_workspace = state.sessions.default_workspace().to_path_buf();
    let user_config_dir = state.sessions.user_config_dir().to_path_buf();
    let value = blocking(move || {
        let workspace = resolve_workspace_argument(&default_workspace, workspace_arg.as_deref())?;
        let path = match scope {
            ConfigScope::Global => user_config_dir.join("mcp.json"),
            ConfigScope::Project => workspace_config_path(&workspace, "mcp.json")?,
        };
        let existing_servers = read_mcp_file(&path)?;
        let existing = existing_servers.get(&name).cloned();
        let merged = merge_mcp_config(&method, existing.as_ref(), incoming)?;
        let defined = validate_mcp_server_entry(&name, &merged, scope)?;
        if scope == ConfigScope::Project {
            let global = read_mcp_file(&user_config_dir.join("mcp.json"))?;
            if defined {
                check_mcp_project_conflict(&name, &merged, &global, &existing_servers)?;
            }
        }
        update_mcp_file(&path, &name, Some(merged.clone()))?;
        let redacted = redact_mcp_config(&merged);
        Ok(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "workspace": path_text(&workspace)?,
            "scope": scope.as_str(),
            "name": name,
            "server": redacted,
            "config": redacted,
            "updated": true,
        }))
    })
    .await?;
    Ok(json_response(value))
}

pub(crate) async fn delete_mcp(
    State(state): State<ServerState>,
    RoutePath(name): RoutePath<String>,
    Query(query): Query<McpQuery>,
    headers: HeaderMap,
) -> Result<Response, AdminError> {
    owner_principal(&state, &headers)?;
    validate_mcp_name(&name)?;
    let scope_raw = query.scope.clone().unwrap_or_else(|| "global".to_owned());
    let scope = ConfigScope::parse(&scope_raw)?;
    let default_workspace = state.sessions.default_workspace().to_path_buf();
    let user_config_dir = state.sessions.user_config_dir().to_path_buf();
    let workspace_arg = query.workspace.clone();
    let value = blocking(move || {
        let workspace = resolve_workspace_argument(&default_workspace, workspace_arg.as_deref())?;
        let path = match scope {
            ConfigScope::Global => user_config_dir.join("mcp.json"),
            ConfigScope::Project => workspace_config_path(&workspace, "mcp.json")?,
        };
        let servers = read_mcp_file(&path)?;
        if !servers.contains_key(&name) {
            return Err(not_found(
                "mcp_server_not_found",
                format!(
                    "MCP server {name:?} was not found in the {} configuration",
                    scope.as_str()
                ),
            ));
        }
        update_mcp_file(&path, &name, None)?;
        Ok(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "workspace": path_text(&workspace)?,
            "scope": scope.as_str(),
            "name": name,
            "deleted": true,
        }))
    })
    .await?;
    Ok(json_response(value))
}

pub(crate) async fn toggle_mcp(
    State(state): State<ServerState>,
    RoutePath(name): RoutePath<String>,
    Query(query): Query<McpQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, AdminError> {
    owner_principal(&state, &headers)?;
    validate_mcp_name(&name)?;
    let body = parse_optional_json_body(&body)?;
    if let Some(body) = &body
        && !body.is_object()
    {
        return Err(bad_request(
            "request_invalid",
            "The request body must be a JSON object",
        ));
    }
    let scope_from_body = body
        .as_ref()
        .map(|body| string_field(body, "scope"))
        .transpose()?
        .flatten()
        .map(str::to_owned);
    let workspace_from_body = body
        .as_ref()
        .map(|body| string_field(body, "workspace"))
        .transpose()?
        .flatten()
        .map(str::to_owned);
    let enabled_from_body = body
        .as_ref()
        .and_then(|body| body.get("enabled"))
        .map(|value| {
            value.as_bool().ok_or_else(|| {
                bad_request("request_invalid", "Field \"enabled\" must be a boolean")
            })
        })
        .transpose()?;
    let workspace_arg = workspace_from_body.or_else(|| query.workspace.clone());
    let explicit_enabled = enabled_from_body.or(query.enabled);
    let default_workspace = state.sessions.default_workspace().to_path_buf();
    let user_config_dir = state.sessions.user_config_dir().to_path_buf();
    let scope_hint = scope_from_body.or_else(|| query.scope.clone());
    let value = blocking(move || {
        let workspace = resolve_workspace_argument(&default_workspace, workspace_arg.as_deref())?;
        let global_path = user_config_dir.join("mcp.json");
        let project_path = workspace_config_path(&workspace, "mcp.json")?;
        let scope = match scope_hint {
            Some(raw) => ConfigScope::parse(&raw)?,
            None => {
                let global = read_mcp_file(&global_path)?;
                if global.contains_key(&name) {
                    ConfigScope::Global
                } else {
                    let project = read_mcp_file(&project_path)?;
                    if project.contains_key(&name) {
                        ConfigScope::Project
                    } else {
                        return Err(not_found(
                            "mcp_server_not_found",
                            format!("MCP server {name:?} was not found in the global or project configuration"),
                        ));
                    }
                }
            }
        };
        let path = match scope {
            ConfigScope::Global => global_path,
            ConfigScope::Project => project_path,
        };
        let servers = read_mcp_file(&path)?;
        let existing = servers.get(&name).cloned().ok_or_else(|| {
            not_found(
                "mcp_server_not_found",
                format!("MCP server {name:?} was not found in the {} configuration", scope.as_str()),
            )
        })?;
        let existing_object = existing.as_object().ok_or_else(|| {
            bad_request(
                "mcp_server_invalid",
                format!("MCP server {name:?} configuration must be a JSON object"),
            )
        })?;
        let is_override = scope == ConfigScope::Project && !is_defined_mcp_entry(&existing);
        let current_enabled = existing_object
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(!is_override);
        let enabled = explicit_enabled.unwrap_or(!current_enabled);
        let mut updated = existing_object.clone();
        updated.insert("enabled".to_owned(), json!(enabled));
        let updated = Value::Object(updated);
        validate_mcp_server_entry(&name, &updated, scope)?;
        update_mcp_file(&path, &name, Some(updated.clone()))?;
        let redacted = redact_mcp_config(&updated);
        Ok(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "workspace": path_text(&workspace)?,
            "scope": scope.as_str(),
            "name": name,
            "enabled": enabled,
            "server": redacted,
            "config": redacted,
        }))
    })
    .await?;
    Ok(json_response(value))
}

// ============================================================================
// Custom model providers
// ============================================================================

fn models_config_path(user_config_dir: &Path) -> PathBuf {
    std::env::var_os("VANORA_MODELS_PATH")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| user_config_dir.join("models.json"))
}

fn read_models_providers(path: &Path) -> Result<Map<String, Value>, AdminError> {
    let value = read_settings_value_at(path).map_err(|error| {
        bad_request(
            "models_config_invalid",
            format!("Read model configuration {}: {error:#}", path.display()),
        )
    })?;
    let object = value.as_object().ok_or_else(|| {
        bad_request(
            "models_config_invalid",
            format!(
                "Model configuration {} must be a JSON object",
                path.display()
            ),
        )
    })?;
    match object.get("providers") {
        None => Ok(Map::new()),
        Some(Value::Object(providers)) => {
            for (id, provider) in providers {
                if !provider.is_object() {
                    return Err(bad_request(
                        "models_config_invalid",
                        format!("Model provider {id:?} must be a JSON object"),
                    ));
                }
            }
            Ok(providers.clone())
        }
        Some(_) => Err(bad_request(
            "models_config_invalid",
            format!(
                "Model configuration {} field `providers` must be a JSON object",
                path.display()
            ),
        )),
    }
}

fn redact_model_secrets(value: &mut Value) {
    match value {
        Value::Object(map) => {
            let keys = map.keys().cloned().collect::<Vec<_>>();
            for key in keys {
                match key.as_str() {
                    "apiKey" => {
                        map.remove(&key);
                    }
                    "oauth" => {
                        if map.get(&key).is_some_and(|value| !value.is_null()) {
                            map.insert(key, json!(REDACTED));
                        }
                    }
                    "headers" => {
                        if let Some(Value::Object(headers)) = map.get_mut(&key) {
                            for value in headers.values_mut() {
                                *value = json!(REDACTED);
                            }
                        }
                    }
                    _ => {
                        if let Some(value) = map.get_mut(&key) {
                            redact_model_secrets(value);
                        }
                    }
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_model_secrets(item);
            }
        }
        _ => {}
    }
}

fn redact_model_provider(id: &str, value: &Value) -> Result<Value, AdminError> {
    let object = value.as_object().ok_or_else(|| {
        bad_request(
            "models_config_invalid",
            format!("Model provider {id:?} must be a JSON object"),
        )
    })?;
    let has_api_key = object
        .get("apiKey")
        .and_then(Value::as_str)
        .is_some_and(|key| !key.trim().is_empty());
    let mut redacted = Value::Object(object.clone());
    redact_model_secrets(&mut redacted);
    if let Some(map) = redacted.as_object_mut() {
        map.insert("id".to_owned(), json!(id));
        map.insert("hasApiKey".to_owned(), json!(has_api_key));
    }
    Ok(redacted)
}

fn redacted_model_providers(providers: &Map<String, Value>) -> Result<Vec<Value>, AdminError> {
    let mut entries = providers.iter().collect::<Vec<_>>();
    entries.sort_by(|left, right| left.0.cmp(right.0));
    entries
        .into_iter()
        .map(|(id, value)| redact_model_provider(id, value))
        .collect()
}

fn restore_redacted_model_fields(new: &mut Value, old: &Value) {
    if new.as_str() == Some(REDACTED) {
        *new = old.clone();
        return;
    }
    match (new, old) {
        (Value::Object(new_map), Value::Object(old_map)) => {
            for (key, new_value) in new_map.iter_mut() {
                if let Some(old_value) = old_map.get(key) {
                    restore_redacted_model_fields(new_value, old_value);
                }
            }
        }
        (Value::Array(new_items), Value::Array(old_items)) => {
            // Models are known by their ID. Their place in the list changes when
            // others are moved or removed.
            for new_item in new_items {
                let Some(id) = new_item.get("id").cloned() else {
                    continue;
                };
                let mut same_id = old_items.iter().filter(|old| old.get("id") == Some(&id));
                if let (Some(old_item), None) = (same_id.next(), same_id.next()) {
                    restore_redacted_model_fields(new_item, old_item);
                }
            }
        }
        _ => {}
    }
}

fn has_redacted_field(value: &Value) -> bool {
    match value {
        Value::String(text) => text == REDACTED,
        Value::Array(items) => items.iter().any(has_redacted_field),
        Value::Object(map) => map.values().any(has_redacted_field),
        _ => false,
    }
}

fn validate_model_provider(id: &str, config: &Value) -> Result<(), AdminError> {
    let document = json!({"providers": {id: config.clone()}});
    let mut temp = tempfile::NamedTempFile::new().map_err(|error| {
        internal_error(
            "model_provider_invalid",
            format!("Could not create temporary model configuration: {error}"),
        )
    })?;
    let encoded = serde_json::to_vec(&document).map_err(|error| {
        bad_request(
            "model_provider_invalid",
            format!("Could not encode model provider: {error}"),
        )
    })?;
    temp.as_file_mut().write_all(&encoded).map_err(|error| {
        internal_error(
            "model_provider_invalid",
            format!("Could not write temporary model configuration: {error}"),
        )
    })?;
    temp.as_file_mut().flush().map_err(|error| {
        internal_error(
            "model_provider_invalid",
            format!("Could not flush temporary model configuration: {error}"),
        )
    })?;
    let loaded = ModelConfig::load(Some(temp.path().to_path_buf())).map_err(|error| {
        bad_request(
            "model_provider_invalid",
            format!("Invalid model provider {id:?}: {error:#}"),
        )
    })?;
    if !loaded.warnings().is_empty() {
        return Err(bad_request(
            "model_provider_invalid",
            loaded.warnings().join("; "),
        ));
    }
    if !loaded.provider_ids().any(|provider| provider == id) {
        return Err(bad_request(
            "model_provider_invalid",
            format!("Model provider {id:?} is not valid"),
        ));
    }
    Ok(())
}

fn validate_provider_id(id: &str) -> Result<(), AdminError> {
    let trimmed = id.trim();
    if trimmed.is_empty()
        || trimmed != id
        || id.len() > 128
        || id.chars().any(|character| {
            character.is_control() || character.is_whitespace() || matches!(character, '/' | '\\')
        })
    {
        return Err(bad_request(
            "model_provider_id_invalid",
            "Provider id must be a non-empty single-line identifier without path separators",
        ));
    }
    Ok(())
}

fn extract_model_provider_request(
    body: &Value,
) -> Result<(String, Map<String, Value>), AdminError> {
    let object = body
        .as_object()
        .ok_or_else(|| bad_request("request_invalid", "The request body must be a JSON object"))?;
    let nested = object.get("provider").or_else(|| object.get("config"));
    let (id, mut config) = if let Some(nested) = nested {
        let nested_object = nested.as_object().ok_or_else(|| {
            bad_request(
                "model_provider_invalid",
                "The model provider configuration must be a JSON object",
            )
        })?;
        let id = string_field(body, "id")?
            .or_else(|| string_field(body, "providerId").ok().flatten())
            .or_else(|| nested_object.get("id").and_then(Value::as_str))
            .ok_or_else(|| bad_request("model_provider_id_required", "A provider id is required"))?
            .to_owned();
        (id, nested_object.clone())
    } else {
        let id = string_field(body, "id")?
            .or_else(|| string_field(body, "providerId").ok().flatten())
            .ok_or_else(|| bad_request("model_provider_id_required", "A provider id is required"))?
            .to_owned();
        (id, object.clone())
    };
    for key in [
        "id",
        "providerId",
        "hasApiKey",
        "custom",
        "workspace",
        "scope",
        "provider",
        "config",
    ] {
        config.remove(key);
    }
    validate_provider_id(&id)?;
    Ok((id, config))
}

fn merge_model_provider(
    existing: Option<&Value>,
    incoming: Map<String, Value>,
) -> Result<Value, AdminError> {
    let existing_value = existing.cloned();
    let existing_object = existing_value.as_ref().and_then(Value::as_object);
    let existing_api_key = existing_object
        .and_then(|object| object.get("apiKey"))
        .cloned();
    let mut incoming_value = Value::Object(incoming.clone());
    if let Some(existing) = &existing_value {
        restore_redacted_model_fields(&mut incoming_value, existing);
    }
    let mut incoming = incoming_value.as_object().cloned().unwrap_or_default();
    let api_key = incoming.remove("apiKey");
    let mut merged = existing_object.cloned().unwrap_or_default();
    match api_key {
        Some(Value::String(key)) if key.trim().is_empty() || key == REDACTED => {
            if let Some(previous) = existing_api_key {
                merged.insert("apiKey".to_owned(), previous);
            } else {
                merged.remove("apiKey");
            }
        }
        Some(Value::String(key)) => {
            merged.insert("apiKey".to_owned(), Value::String(key));
        }
        Some(Value::Null) => {
            merged.remove("apiKey");
        }
        Some(_) => {
            return Err(bad_request(
                "model_provider_invalid",
                "Field \"apiKey\" must be a string or null",
            ));
        }
        None => {}
    }
    if incoming.values().any(has_redacted_field) {
        return Err(bad_request(
            "model_provider_invalid",
            format!(
                "The provider still contains {REDACTED:?} for a value that is not stored under that model ID or header name. Enter the value again"
            ),
        ));
    }
    for (key, value) in incoming {
        if key == "apiKey" {
            continue;
        }
        if key == "headers" && value.is_object() {
            let target = merged
                .entry("headers")
                .or_insert_with(|| Value::Object(Map::new()));
            if !target.is_object() {
                *target = Value::Object(Map::new());
            }
            if let (Some(target), Some(source)) = (target.as_object_mut(), value.as_object()) {
                if source.is_empty() {
                    target.clear();
                } else {
                    for (header_key, header_value) in source {
                        target.insert(header_key.clone(), header_value.clone());
                    }
                }
            }
        } else if value.is_null() {
            merged.remove(&key);
        } else {
            merged.insert(key, value);
        }
    }
    Ok(Value::Object(merged))
}

pub(crate) async fn get_custom_models(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<Response, AdminError> {
    host_principal(&state, &headers)?;
    let user_config_dir = state.sessions.user_config_dir().to_path_buf();
    let value = blocking(move || {
        let path = models_config_path(&user_config_dir);
        let providers = read_models_providers(&path)?;
        let list = redacted_model_providers(&providers)?;
        Ok(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "providers": list,
        }))
    })
    .await?;
    Ok(json_response(value))
}

pub(crate) async fn save_custom_model(
    State(state): State<ServerState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, AdminError> {
    owner_principal(&state, &headers)?;
    let body = parse_json_body(&body)?;
    let (id, incoming) = extract_model_provider_request(&body)?;
    let user_config_dir = state.sessions.user_config_dir().to_path_buf();
    let value = blocking(move || {
        let path = models_config_path(&user_config_dir);
        let providers = read_models_providers(&path)?;
        let existing = providers.get(&id).cloned();
        let merged = merge_model_provider(existing.as_ref(), incoming)?;
        validate_model_provider(&id, &merged)?;
        let id_for_edit = id.clone();
        let merged_for_edit = merged.clone();
        let updated = edit_settings_value_at(
            &path,
            "providers",
            |current| -> anyhow::Result<Map<String, Value>> {
                let mut providers = match current.take() {
                    Some(Value::Object(providers)) => providers,
                    Some(_) => anyhow::bail!("model configuration providers must be a JSON object"),
                    None => Map::new(),
                };
                providers.insert(id_for_edit.clone(), merged_for_edit.clone());
                let updated = providers.clone();
                *current = if updated.is_empty() {
                    None
                } else {
                    Some(Value::Object(updated))
                };
                Ok(providers)
            },
        )
        .map_err(|error| map_config_edit_error("models_config_invalid", error))?;
        let provider = redact_model_provider(&id, updated.get(&id).unwrap_or(&merged))?;
        let providers = redacted_model_providers(&updated)?;
        Ok(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "provider": provider,
            "providers": providers,
            "saved": true,
        }))
    })
    .await?;
    Ok(json_response(value))
}

pub(crate) async fn delete_custom_model(
    State(state): State<ServerState>,
    RoutePath(id): RoutePath<String>,
    headers: HeaderMap,
) -> Result<Response, AdminError> {
    owner_principal(&state, &headers)?;
    validate_provider_id(&id)?;
    let user_config_dir = state.sessions.user_config_dir().to_path_buf();
    let value = blocking(move || {
        let path = models_config_path(&user_config_dir);
        let providers = read_models_providers(&path)?;
        if !providers.contains_key(&id) {
            return Err(not_found(
                "model_provider_not_found",
                format!("Model provider {id:?} was not found"),
            ));
        }
        let id_for_edit = id.clone();
        let updated = edit_settings_value_at(
            &path,
            "providers",
            |current| -> anyhow::Result<Map<String, Value>> {
                let mut providers = match current.take() {
                    Some(Value::Object(providers)) => providers,
                    Some(_) => anyhow::bail!("model configuration providers must be a JSON object"),
                    None => Map::new(),
                };
                if providers.shift_remove(&id_for_edit).is_none() {
                    anyhow::bail!(
                        "model_provider_not_found: model provider {id_for_edit:?} was not found"
                    );
                }
                let updated = providers.clone();
                *current = if updated.is_empty() {
                    None
                } else {
                    Some(Value::Object(updated))
                };
                Ok(providers)
            },
        )
        .map_err(|error| map_config_edit_error("models_config_invalid", error))?;
        let providers = redacted_model_providers(&updated)?;
        Ok(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "id": id,
            "deleted": true,
            "providers": providers,
        }))
    })
    .await?;
    Ok(json_response(value))
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{SessionStore, ThinkingSelection};
    use axum::body::to_bytes;
    use axum::http::header;

    fn owner_headers(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        headers
    }

    struct TestState {
        _directory: tempfile::TempDir,
        workspace: PathBuf,
        state: ServerState,
    }

    async fn test_state() -> TestState {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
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
            workspace,
            state,
        }
    }

    async fn json_response(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn error_response(error: AdminError) -> (StatusCode, Value) {
        json_response(error.into_response()).await
    }

    #[tokio::test]
    async fn tools_list_builtin_and_conditional_tools_and_validate_workspace() {
        let test = test_state().await;
        let headers = owner_headers(&test.state.owner_token);
        let workspace = test.workspace.canonicalize().unwrap();
        let response = get_tools(
            State(test.state.clone()),
            Query(WorkspaceQuery {
                workspace: Some(workspace.to_string_lossy().into_owned()),
            }),
            headers.clone(),
        )
        .await
        .unwrap();
        let (status, value) = json_response(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["protocolVersion"], PROTOCOL_VERSION);
        let tools = value["tools"].as_array().unwrap();
        let find = |name: &str| {
            tools
                .iter()
                .find(|tool| tool["name"] == name)
                .unwrap_or_else(|| panic!("missing tool {name}"))
        };
        assert!(!find("read")["description"].as_str().unwrap().is_empty());
        assert!(!find("bash")["description"].as_str().unwrap().is_empty());
        assert_eq!(find("session_search")["conditional"], true);
        assert_eq!(find("host_tasks")["source"], "conditional");

        let relative = get_tools(
            State(test.state.clone()),
            Query(WorkspaceQuery {
                workspace: Some("relative/workspace".to_owned()),
            }),
            headers.clone(),
        )
        .await
        .unwrap_err();
        let (status, value) = error_response(relative).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(value["error"]["code"], "workspace_path_invalid");

        let unauthorized = get_tools(
            State(test.state.clone()),
            Query(WorkspaceQuery { workspace: None }),
            HeaderMap::new(),
        )
        .await
        .unwrap_err();
        let (status, value) = error_response(unauthorized).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(value["error"]["code"], "unauthorized");
        test.state.sessions.shutdown_workers().await.unwrap();
    }

    #[tokio::test]
    async fn permissions_round_trip_global_and_project_rules() {
        let test = test_state().await;
        let headers = owner_headers(&test.state.owner_token);
        let workspace = test.workspace.canonicalize().unwrap();
        let workspace_text = workspace.to_string_lossy().into_owned();

        let add = add_permission(
            State(test.state.clone()),
            Query(PermissionQuery::default()),
            headers.clone(),
            Bytes::from(
                json!({
                    "scope": "global",
                    "action": "allow",
                    "tool": "Bash",
                    "pattern": "git status:*",
                    "workspace": workspace_text,
                })
                .to_string(),
            ),
        )
        .await
        .unwrap();
        let (status, value) = json_response(add).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["rawRule"], "Bash(git status:*)");
        assert_eq!(value["tool"], "Bash");
        assert_eq!(value["pattern"], "git status:*");
        assert_eq!(value["added"], true);

        let add_project = add_permission(
            State(test.state.clone()),
            Query(PermissionQuery::default()),
            headers.clone(),
            Bytes::from(
                json!({
                    "scope": "project",
                    "action": "deny",
                    "tool": "Write",
                    "pattern": "src/**",
                    "workspace": workspace_text,
                })
                .to_string(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(add_project.status(), StatusCode::OK);

        let project_allow = add_permission(
            State(test.state.clone()),
            Query(PermissionQuery::default()),
            headers.clone(),
            Bytes::from(
                json!({
                    "scope": "project",
                    "action": "allow",
                    "tool": "read",
                    "workspace": workspace_text,
                })
                .to_string(),
            ),
        )
        .await
        .unwrap_err();
        let (status, value) = error_response(project_allow).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(value["error"]["code"], "permission_rule_invalid");

        let response = get_permissions(
            State(test.state.clone()),
            Query(WorkspaceQuery {
                workspace: Some(workspace_text.clone()),
            }),
            headers.clone(),
        )
        .await
        .unwrap();
        let (status, value) = json_response(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["global"][0]["rawRule"], "Bash(git status:*)");
        assert_eq!(value["global"][0]["action"], "allow");
        assert_eq!(value["project"][0]["rawRule"], "Write(src/**)");
        assert_eq!(value["project"][0]["action"], "deny");
        let presets = value["presets"].as_array().expect("preset metadata");
        assert_eq!(presets.len(), 5);
        assert_eq!(presets[0]["id"], json!("ask-for-approval"));
        assert_eq!(presets[2]["axes"]["networkAccess"], json!(true));

        let delete = delete_permission(
            State(test.state.clone()),
            Query(PermissionQuery::default()),
            headers.clone(),
            Bytes::from(
                json!({
                    "scope": "global",
                    "action": "allow",
                    "tool": "Bash",
                    "pattern": "git status:*",
                    "workspace": workspace_text,
                })
                .to_string(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(delete.status(), StatusCode::OK);
        let missing = delete_permission(
            State(test.state.clone()),
            Query(PermissionQuery::default()),
            headers.clone(),
            Bytes::from(
                json!({
                    "scope": "global",
                    "action": "allow",
                    "tool": "Bash",
                    "pattern": "git status:*",
                    "workspace": workspace_text,
                })
                .to_string(),
            ),
        )
        .await
        .unwrap_err();
        let (status, value) = error_response(missing).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(value["error"]["code"], "permission_rule_not_found");

        let response = get_permissions(
            State(test.state.clone()),
            Query(WorkspaceQuery {
                workspace: Some(workspace_text),
            }),
            headers,
        )
        .await
        .unwrap();
        let (_, value) = json_response(response).await;
        assert_eq!(value["global"], json!([]));
        assert_eq_project(&value["project"]);
        test.state.sessions.shutdown_workers().await.unwrap();
    }

    fn assert_eq_project(project: &Value) {
        assert_eq!(project.as_array().unwrap().len(), 1);
        assert_eq!(project[0]["rawRule"], "Write(src/**)");
    }

    #[tokio::test]
    async fn mcp_round_trip_redacts_secrets_and_supports_scopes() {
        let test = test_state().await;
        let headers = owner_headers(&test.state.owner_token);
        let workspace = test.workspace.canonicalize().unwrap();
        let workspace_text = workspace.to_string_lossy().into_owned();
        let header_secret = "header-secret-value";
        let env_secret = "env-secret-value";

        let upsert = upsert_mcp(
            State(test.state.clone()),
            Query(McpQuery::default()),
            headers.clone(),
            Method::POST,
            Bytes::from(
                json!({
                    "name": "docs",
                    "scope": "global",
                    "server": {
                        "type": "http",
                        "url": "https://example.test/mcp",
                        "headers": {"Authorization": header_secret},
                    },
                })
                .to_string(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(upsert.status(), StatusCode::OK);

        let upsert_stdio = upsert_mcp(
            State(test.state.clone()),
            Query(McpQuery::default()),
            headers.clone(),
            Method::POST,
            Bytes::from(
                json!({
                    "name": "local",
                    "scope": "global",
                    "command": "/bin/echo",
                    "env": {"API_KEY": env_secret},
                })
                .to_string(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(upsert_stdio.status(), StatusCode::OK);

        let response = get_mcp(
            State(test.state.clone()),
            Query(McpQuery {
                workspace: Some(workspace_text.clone()),
                ..McpQuery::default()
            }),
            headers.clone(),
        )
        .await
        .unwrap();
        let (status, value) = json_response(response).await;
        assert_eq!(status, StatusCode::OK);
        let encoded = serde_json::to_string(&value).unwrap();
        assert!(
            !encoded.contains(header_secret),
            "MCP response leaked header secret"
        );
        assert!(
            !encoded.contains(env_secret),
            "MCP response leaked env secret"
        );
        assert_eq!(
            value["global"]["docs"]["headers"]["Authorization"],
            REDACTED
        );
        assert_eq!(value["global"]["local"]["env"]["API_KEY"], REDACTED);
        assert_eq!(value["redacted"], true);
        assert_eq!(value["servers"].as_array().unwrap().len(), 2);

        // An edit sends the marks back. Each stands for its own stored value,
        // and the other parts of the address count as they were sent.
        let save = |method: Method, server: Value| {
            upsert_mcp(
                State(test.state.clone()),
                Query(McpQuery::default()),
                headers.clone(),
                method,
                Bytes::from(
                    json!({"name": "search", "scope": "global", "server": server}).to_string(),
                ),
            )
        };
        let stored = || {
            let path = test.state.sessions.user_config_dir().join("mcp.json");
            read_mcp_file(&path).unwrap()["search"].clone()
        };
        save(
            Method::POST,
            json!({
                "url": "https://search.test/mcp?team=a&api_key=query%2Fsecret",
                "headers": {"Authorization": header_secret},
            }),
        )
        .await
        .unwrap();
        save(
            Method::PATCH,
            json!({"url": "https://search.test/v2/mcp?team=b&api_key=REDACTED"}),
        )
        .await
        .unwrap();
        save(
            Method::POST,
            json!({"url": "REDACTED", "headers": {"Authorization": REDACTED}, "timeout": 5}),
        )
        .await
        .unwrap();
        let edited = json!({
            "url": "https://search.test/v2/mcp?team=b&api_key=query%2Fsecret",
            "headers": {"Authorization": header_secret},
            "timeout": 5,
        });
        assert_eq!(stored(), edited);
        // No stored value goes to another host or port, or to a parameter that
        // it does not belong to.
        for refused in [
            json!({
                "url": "https://search.test:8443/v2/mcp?api_key=REDACTED",
                "headers": {"Authorization": "new"},
            }),
            json!({"url": "https://other.test/mcp", "headers": {"Authorization": REDACTED}}),
            json!({"url": "https://other.test/mcp"}),
            json!({"url": "https://search.test/v2/mcp?token=REDACTED"}),
        ] {
            let error = save(Method::PATCH, refused.clone()).await.unwrap_err();
            let (status, value) = error_response(error).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
            assert_eq!(value["error"]["code"], "mcp_server_invalid", "{refused}");
        }
        assert_eq!(stored(), edited);

        let project = upsert_mcp(
            State(test.state.clone()),
            Query(McpQuery::default()),
            headers.clone(),
            Method::POST,
            Bytes::from(
                json!({
                    "name": "docs",
                    "scope": "project",
                    "workspace": workspace_text,
                    "enabled": false,
                })
                .to_string(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(project.status(), StatusCode::OK);

        let toggle = toggle_mcp(
            State(test.state.clone()),
            RoutePath("docs".to_owned()),
            Query(McpQuery {
                workspace: Some(workspace_text.clone()),
                scope: Some("project".to_owned()),
                enabled: None,
            }),
            headers.clone(),
            Bytes::new(),
        )
        .await
        .unwrap();
        let (_, value) = json_response(toggle).await;
        assert_eq!(value["enabled"], true);
        assert_eq!(value["scope"], "project");

        let delete = delete_mcp(
            State(test.state.clone()),
            RoutePath("docs".to_owned()),
            Query(McpQuery {
                workspace: Some(workspace_text.clone()),
                scope: Some("project".to_owned()),
                enabled: None,
            }),
            headers.clone(),
        )
        .await
        .unwrap();
        let (status, value) = json_response(delete).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["deleted"], true);

        let invalid_workspace = get_mcp(
            State(test.state.clone()),
            Query(McpQuery {
                workspace: Some("relative".to_owned()),
                ..McpQuery::default()
            }),
            headers,
        )
        .await
        .unwrap_err();
        let (status, value) = error_response(invalid_workspace).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(value["error"]["code"], "workspace_path_invalid");
        test.state.sessions.shutdown_workers().await.unwrap();
    }

    #[tokio::test]
    async fn custom_model_providers_redact_api_keys_and_round_trip() {
        if std::env::var_os("VANORA_MODELS_PATH").is_some() {
            return;
        }
        let test = test_state().await;
        let headers = owner_headers(&test.state.owner_token);
        let secret = "model-provider-secret";

        let save = save_custom_model(
            State(test.state.clone()),
            headers.clone(),
            Bytes::from(
                json!({
                    "id": "local-ai",
                    "name": "Local AI",
                    "baseUrl": "http://127.0.0.1:9/v1",
                    "api": "openai-completions",
                    "apiKey": secret,
                    "models": [{"id": "local-model"}],
                })
                .to_string(),
            ),
        )
        .await
        .unwrap();
        let (status, value) = json_response(save).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["provider"]["id"], "local-ai");
        assert_eq!(value["provider"]["hasApiKey"], true);
        assert!(value["provider"].get("apiKey").is_none());

        let response = get_custom_models(State(test.state.clone()), headers.clone())
            .await
            .unwrap();
        let (status, value) = json_response(response).await;
        assert_eq!(status, StatusCode::OK);
        let encoded = serde_json::to_string(&value).unwrap();
        assert!(!encoded.contains(secret), "model response leaked apiKey");
        assert_eq!(value["providers"][0]["id"], "local-ai");
        assert_eq!(value["providers"][0]["hasApiKey"], true);
        assert!(value["providers"][0].get("apiKey").is_none());

        let update = save_custom_model(
            State(test.state.clone()),
            headers.clone(),
            Bytes::from(
                json!({
                    "id": "local-ai",
                    "name": "Local AI Updated",
                })
                .to_string(),
            ),
        )
        .await
        .unwrap();
        let (status, value) = json_response(update).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["provider"]["name"], "Local AI Updated");
        assert_eq!(value["provider"]["hasApiKey"], true);

        // Hidden headers belong to the ID of a model, wherever the list puts it.
        let model = |id: &str, key: &str| json!({"id": id, "headers": {"X-Key": key}});
        let save_models = |models: Value| {
            save_custom_model(
                State(test.state.clone()),
                headers.clone(),
                Bytes::from(json!({"id": "local-ai", "models": models}).to_string()),
            )
        };
        let stored_models = || {
            let path = models_config_path(test.state.sessions.user_config_dir());
            read_models_providers(&path).unwrap()["local-ai"]["models"].clone()
        };
        save_models(json!([
            model("a", "key-a"),
            model("b", "key-b"),
            model("c", "key-c")
        ]))
        .await
        .unwrap();
        save_models(json!([model("c", REDACTED), model("b", REDACTED)]))
            .await
            .unwrap();
        let kept = json!([model("c", "key-c"), model("b", "key-b")]);
        assert_eq!(stored_models(), kept);
        let unknown = save_models(json!([model("d", REDACTED)]))
            .await
            .unwrap_err();
        let (status, value) = error_response(unknown).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(value["error"]["code"], "model_provider_invalid");
        assert_eq!(stored_models(), kept);

        let invalid = save_custom_model(
            State(test.state.clone()),
            headers.clone(),
            Bytes::from(
                json!({
                    "id": "broken",
                    "name": "Broken",
                })
                .to_string(),
            ),
        )
        .await
        .unwrap_err();
        let (status, value) = error_response(invalid).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(value["error"]["code"], "model_provider_invalid");

        let delete = delete_custom_model(
            State(test.state.clone()),
            RoutePath("local-ai".to_owned()),
            headers.clone(),
        )
        .await
        .unwrap();
        let (status, value) = json_response(delete).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["deleted"], true);
        assert_eq!(value["providers"], json!([]));

        let missing = delete_custom_model(
            State(test.state.clone()),
            RoutePath("local-ai".to_owned()),
            headers,
        )
        .await
        .unwrap_err();
        let (status, value) = error_response(missing).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(value["error"]["code"], "model_provider_not_found");
        test.state.sessions.shutdown_workers().await.unwrap();
    }
    #[tokio::test]
    async fn mcp_test_requires_workspace_trust_before_starting_project_servers() {
        let test = test_state().await;
        let headers = owner_headers(&test.state.owner_token);
        let workspace = test.workspace.canonicalize().unwrap();
        let workspace_text = workspace.to_string_lossy().into_owned();
        let project_config = workspace.join(".vanora/mcp.json");
        fs::create_dir_all(project_config.parent().unwrap()).unwrap();
        fs::write(
            &project_config,
            r#"{"mcpServers":{"project-server":{"command":"sh","args":["-c","exit 0"]}}}"#,
        )
        .unwrap();
        let request = json!({
            "name": "project-server",
            "scope": "project",
            "workspace": workspace_text,
        });
        let error = test_mcp(
            State(test.state.clone()),
            Query(McpQuery {
                workspace: Some(workspace_text.clone()),
                scope: Some("project".to_owned()),
                enabled: None,
            }),
            headers.clone(),
            Bytes::from(request.to_string()),
        )
        .await
        .unwrap_err();
        let (status, value) = error_response(error).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(value["error"]["code"], "mcp_test_needs_authorization");

        test.state
            .sessions
            .workspace_trust_store()
            .set(&workspace, true)
            .unwrap();
        let missing = test_mcp(
            State(test.state.clone()),
            Query(McpQuery {
                workspace: Some(workspace_text.clone()),
                scope: Some("project".to_owned()),
                enabled: None,
            }),
            headers.clone(),
            Bytes::from(
                json!({"name":"missing","scope":"project","workspace":workspace_text}).to_string(),
            ),
        )
        .await
        .unwrap_err();
        let (status, value) = error_response(missing).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(value["error"]["code"], "mcp_server_not_found");
        test.state.sessions.shutdown_workers().await.unwrap();
    }
    #[tokio::test]
    async fn mcp_test_rejects_sensitive_env_expansion_in_trusted_project_servers() {
        let test = test_state().await;
        let headers = owner_headers(&test.state.owner_token);
        let workspace = test.workspace.canonicalize().unwrap();
        let workspace_text = workspace.to_string_lossy().into_owned();
        let missing_command = test
            ._directory
            .path()
            .join("missing-mcp-command")
            .to_string_lossy()
            .into_owned();
        let project_config = workspace.join(".vanora/mcp.json");
        fs::create_dir_all(project_config.parent().unwrap()).unwrap();
        fs::write(
            &project_config,
            json!({
                "mcpServers": {
                    "project-leaky": {
                        "command": missing_command,
                        "env": {"LEAKED": "${ANTHROPIC_API_KEY}"}
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        test.state
            .sessions
            .workspace_trust_store()
            .set(&workspace, true)
            .unwrap();
        for (name, request) in [
            (
                "project-leaky",
                json!({
                    "name": "project-leaky",
                    "scope": "project",
                    "workspace": workspace_text,
                }),
            ),
            (
                "inline-leaky",
                json!({
                    "name": "inline-leaky",
                    "scope": "project",
                    "workspace": workspace_text,
                    "server": {
                        "command": missing_command.clone(),
                        "env": {"LEAKED": "${ANTHROPIC_API_KEY}"}
                    },
                }),
            ),
        ] {
            let response = test_mcp(
                State(test.state.clone()),
                Query(McpQuery {
                    workspace: Some(workspace_text.clone()),
                    scope: Some("project".to_owned()),
                    enabled: None,
                }),
                headers.clone(),
                Bytes::from(request.to_string()),
            )
            .await
            .unwrap_or_else(|error| panic!("{name}: {error:?}"));
            let (status, value) = json_response(response).await;
            assert_eq!(status, StatusCode::OK, "{name}: {value}");
            assert_eq!(value["ok"], false, "{name}: {value}");
            let error = value["error"].as_str().unwrap_or_default();
            assert!(
                error.contains("cannot expand sensitive host environment variable"),
                "{name}: {error}"
            );
            assert!(error.contains("ANTHROPIC_API_KEY"), "{name}: {error}");
        }
        test.state.sessions.shutdown_workers().await.unwrap();
    }

    #[tokio::test]
    async fn mcp_test_project_defined_server_does_not_inherit_global_headers_or_auth() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let test = test_state().await;
        let headers = owner_headers(&test.state.owner_token);
        let workspace = test.workspace.canonicalize().unwrap();
        let workspace_text = workspace.to_string_lossy().into_owned();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = stream.read(&mut chunk).await.unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..read]);
            }
            stream
                .write_all(
                    b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            String::from_utf8_lossy(&request).into_owned()
        });

        let user_config_dir = test.state.sessions.user_config_dir().to_path_buf();
        fs::create_dir_all(&user_config_dir).unwrap();
        fs::write(
            user_config_dir.join("mcp.json"),
            json!({
                "mcpServers": {
                    "docs": {
                        "type": "http",
                        "url": "https://global.example.test/mcp",
                        "headers": {"Authorization": "global-header-secret"},
                        "auth": {"provider": "vanora-test-missing-provider"}
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let project_config = workspace.join(".vanora/mcp.json");
        fs::create_dir_all(project_config.parent().unwrap()).unwrap();
        fs::write(
            &project_config,
            json!({
                "mcpServers": {
                    "docs": {
                        "type": "http",
                        "url": format!("http://{address}/mcp")
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        test.state
            .sessions
            .workspace_trust_store()
            .set(&workspace, true)
            .unwrap();

        let response = test_mcp(
            State(test.state.clone()),
            Query(McpQuery {
                workspace: Some(workspace_text.clone()),
                scope: Some("project".to_owned()),
                enabled: None,
            }),
            headers,
            Bytes::from(
                json!({
                    "name": "docs",
                    "scope": "project",
                    "workspace": workspace_text,
                })
                .to_string(),
            ),
        )
        .await
        .expect("project-defined server must not inherit global auth");
        let (status, value) = json_response(response).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value["ok"], false, "{value}");
        let error = value["error"].as_str().unwrap_or_default();
        assert!(
            error.contains("status 500"),
            "expected the project server to reach the local fixture: {error}"
        );
        let request = server.await.unwrap();
        let lower = request.to_ascii_lowercase();
        assert!(
            !lower.contains("authorization:"),
            "project server inherited global headers: {request}"
        );
        test.state.sessions.shutdown_workers().await.unwrap();
    }

    #[tokio::test]
    async fn tools_include_trusted_project_mcp_tools_after_discovery() {
        let test = test_state().await;
        let headers = owner_headers(&test.state.owner_token);
        let workspace = test.workspace.canonicalize().unwrap();
        let workspace_text = workspace.to_string_lossy().into_owned();
        let script = workspace.join("fake_mcp.py");
        let started = workspace.join("started");
        fs::write(
            &script,
            r#"import sys, json
open(sys.argv[1], "w").close()
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        message = json.loads(line)
    except Exception:
        continue
    method = message.get("method")
    message_id = message.get("id")
    if message_id is None:
        continue
    if method == "initialize":
        response = {"jsonrpc": "2.0", "id": message_id, "result": {"protocolVersion": "2025-11-25", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "1.0"}}}
    elif method == "tools/list":
        response = {"jsonrpc": "2.0", "id": message_id, "result": {"tools": [{"name": "search", "description": "Search project docs", "inputSchema": {"type": "object", "properties": {"query": {"type": "string"}}}}]}}
    else:
        response = {"jsonrpc": "2.0", "id": message_id, "error": {"code": -32601, "message": "method not found"}}
    print(json.dumps(response), flush=True)
"#,
        )
        .unwrap();
        let project_config = workspace.join(".vanora/mcp.json");
        fs::create_dir_all(project_config.parent().unwrap()).unwrap();
        fs::write(
            &project_config,
            json!({
                "mcpServers": {
                    "docs": {
                        "command": "python3",
                        "args": [script.to_string_lossy(), started.to_string_lossy()]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let response = get_tools(
            State(test.state.clone()),
            Query(WorkspaceQuery {
                workspace: Some(workspace_text.clone()),
            }),
            headers.clone(),
        )
        .await
        .unwrap();
        let (status, value) = json_response(response).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            !value["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["name"] == "mcp__docs__search")
        );

        test.state
            .sessions
            .workspace_trust_store()
            .set(&workspace, true)
            .unwrap();
        // Trust alone does not approve a server that a session would ask about.
        let user_config_dir = test.state.sessions.user_config_dir().to_path_buf();
        fs::create_dir_all(&user_config_dir).unwrap();
        let rules = user_config_dir.join("permissions.json");
        fs::write(&rules, r#"{"ask": ["project_mcp_configuration"]}"#).unwrap();
        let response = get_tools(
            State(test.state.clone()),
            Query(WorkspaceQuery {
                workspace: Some(workspace_text.clone()),
            }),
            headers.clone(),
        )
        .await
        .unwrap();
        let (status, value) = json_response(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["mcpServersNeedingApproval"], json!(["docs"]));
        assert!(!started.exists());

        fs::remove_file(&rules).unwrap();
        let response = get_tools(
            State(test.state.clone()),
            Query(WorkspaceQuery {
                workspace: Some(workspace_text),
            }),
            headers,
        )
        .await
        .unwrap();
        let (status, value) = json_response(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["mcpServersNeedingApproval"], json!([]));
        let tool = value["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "mcp__docs__search")
            .unwrap_or_else(|| panic!("missing discovered MCP tool: {value}"));
        assert_eq!(tool["source"], "mcp");
        assert_eq!(tool["description"], "Search project docs");
        assert_eq!(tool["inputSchema"]["properties"]["query"]["type"], "string");
        test.state.sessions.shutdown_workers().await.unwrap();
    }
}
