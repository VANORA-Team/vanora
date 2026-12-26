//! Wire rules for MCP 2026-07-28. Stateful requests keep the negotiated session protocol.
//! The MCP server in [`crate::runtime::mcp_server`] shares the names defined here.

use std::collections::HashSet;

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Map, Value, json};

use super::protocol::initialize_params;

pub(in crate::runtime) const VERSION: &str = "2026-07-28";
pub(super) const HEADER_MISMATCH: i64 = -32020;
pub(in crate::runtime) const UNSUPPORTED_VERSION: i32 = -32022;

// `_meta` keys by which each request describes its client, and each result its server.
pub(in crate::runtime) const PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
pub(in crate::runtime) const CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";
pub(in crate::runtime) const CLIENT_CAPABILITIES: &str =
    "io.modelcontextprotocol/clientCapabilities";
pub(in crate::runtime) const LOG_LEVEL: &str = "io.modelcontextprotocol/logLevel";
pub(in crate::runtime) const SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";

pub(super) fn add_metadata(params: &mut Value) {
    // Repeat the identity and capabilities sent in initialize. A stateless
    // request cannot assume the server retained anything from discovery.
    let mut client = initialize_params();
    let meta = &mut params["_meta"];
    meta[PROTOCOL_VERSION] = VERSION.into();
    meta[CLIENT_INFO] = client["clientInfo"].take();
    meta[CLIENT_CAPABILITIES] = client["capabilities"].take();
    meta[LOG_LEVEL] = "info".into();
}

pub(super) fn validate_discovery(value: &Value) -> Result<()> {
    let versions = value["supportedVersions"]
        .as_array()
        .context("MCP server/discover has no supportedVersions")?;
    ensure!(
        versions.iter().all(Value::is_string) && versions.iter().any(|v| v == VERSION),
        "MCP server/discover must include {VERSION} in supportedVersions"
    );
    ensure!(
        value["capabilities"].is_object() && value.get("instructions").is_none_or(Value::is_string),
        "invalid MCP server/discover capabilities or instructions"
    );
    Ok(())
}

/// Reuse the same empty root list as the stateful request handler. Servers
/// cannot opt the client into sampling or other unadvertised capabilities.
pub(super) fn needs_input(method: &str, result: &Value, params: &mut Value) -> Result<bool> {
    ensure!(result.is_object(), "invalid MCP {method} result");
    match result.get("resultType") {
        None => return Ok(false),
        Some(kind) if kind == "complete" => return Ok(false),
        Some(kind)
            if kind == "input_required" && matches!(method, "tools/call" | "resources/read") => {}
        Some(kind) => bail!("unsupported MCP {method} result type {kind}"),
    }
    let mut responses = Map::new();
    if let Some(requests) = result.get("inputRequests") {
        for (key, request) in requests.as_object().context("invalid MCP inputRequests")? {
            ensure!(
                request.get("params").is_none_or(Value::is_object),
                "invalid MCP input request parameters"
            );
            let response = match request["method"]
                .as_str()
                .context("missing MCP input method")?
            {
                "roots/list" => json!({"roots":[]}),
                "ping" => json!({}),
                method => bail!("unsupported MCP input request {method:?}"),
            };
            responses.insert(key.clone(), response);
        }
    }
    let params = params
        .as_object_mut()
        .context("invalid MCP request parameters")?;
    params.remove("requestState");
    if let Some(state) = result.get("requestState") {
        ensure!(state.is_string(), "invalid MCP requestState");
        params.insert("requestState".into(), state.clone());
    } else {
        ensure!(
            !responses.is_empty(),
            "MCP requested input without requests or state"
        );
    }
    params.insert("inputResponses".into(), Value::Object(responses));
    Ok(true)
}

pub(super) struct Binding {
    path: Vec<String>,
    header: HeaderName,
}

/// An annotation must be reachable solely through object properties. In
/// particular a server cannot turn arbitrary example data into headers.
pub(super) fn bindings(schema: &Value) -> Result<Vec<Binding>> {
    fn visit(
        value: &Value,
        path: Option<&mut Vec<String>>,
        seen: &mut HashSet<HeaderName>,
        bindings: &mut Vec<Binding>,
    ) -> Result<()> {
        if let Some(values) = value.as_array() {
            for nested in values {
                visit(nested, None, seen, bindings)?;
            }
        }
        let Some(schema) = value.as_object() else {
            return Ok(());
        };
        if let Some(annotation) = schema.get("x-mcp-header") {
            let path = path
                .as_deref()
                .filter(|path| !path.is_empty())
                .context("x-mcp-header must annotate an object property")?;
            let name = annotation
                .as_str()
                .filter(|s| !s.is_empty())
                .context("invalid x-mcp-header")?;
            let header = HeaderName::from_bytes(format!("mcp-param-{name}").as_bytes())?;
            ensure!(
                seen.insert(header.clone()),
                "duplicate x-mcp-header {name:?}"
            );
            let mut types = match value["type"].as_array() {
                Some(types) => types.as_slice(),
                None => std::slice::from_ref(&value["type"]),
            }
            .iter()
            .filter(|t| *t != "null");
            ensure!(
                matches!(
                    types.next().and_then(Value::as_str),
                    Some("integer" | "string" | "boolean")
                ) && types.next().is_none(),
                "x-mcp-header must annotate a primitive string, integer, or boolean"
            );
            bindings.push(Binding {
                path: path.clone(),
                header,
            });
        }
        let mut path = path;
        for (key, nested) in schema {
            match key.as_str() {
                "const" | "default" | "enum" | "examples" | "x-mcp-header" => {}
                "properties" => match (path.as_deref_mut(), nested.as_object()) {
                    (Some(path), Some(properties)) => {
                        for (key, property) in properties {
                            path.push(key.clone());
                            visit(property, Some(path), seen, bindings)?;
                            path.pop();
                        }
                    }
                    _ => visit(nested, None, seen, bindings)?,
                },
                _ => visit(nested, None, seen, bindings)?,
            }
        }
        Ok(())
    }
    let mut bindings = Vec::new();
    visit(
        schema,
        Some(&mut Vec::new()),
        &mut HashSet::new(),
        &mut bindings,
    )?;
    Ok(bindings)
}

fn encode(value: &str) -> Result<HeaderValue> {
    // Escape controls, whitespace at the ends and the escape syntax itself.
    let mut header = if value.trim() == value
        && !(value.starts_with("=?base64?") && value.ends_with("?="))
        && value.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
    {
        HeaderValue::from_str(value)?
    } else {
        HeaderValue::from_str(&format!("=?base64?{}?=", STANDARD.encode(value)))?
    };
    header.set_sensitive(true);
    Ok(header)
}

pub(super) fn mirror_request(
    headers: &mut HeaderMap,
    message: &Value,
    bindings: &[Binding],
) -> Result<()> {
    let method = message["method"].as_str().context("missing MCP method")?;
    headers.insert("mcp-method", HeaderValue::from_str(method)?);
    let params = &message["params"];
    let name = match method {
        "tools/call" | "prompts/get" => params["name"].as_str(),
        "resources/read" => params["uri"].as_str(),
        _ => None,
    };
    if let Some(name) = name {
        headers.insert("mcp-name", encode(name)?);
    }
    for binding in bindings {
        let value = binding
            .path
            .iter()
            .fold(&params["arguments"], |arg, key| &arg[key]);
        let value = match value {
            Value::String(s) => encode(s)?,
            Value::Bool(_) => HeaderValue::from_str(&value.to_string())?,
            Value::Number(n) if n.is_i64() || n.is_u64() => HeaderValue::from_str(&n.to_string())?,
            _ => continue,
        };
        headers.insert(binding.header.clone(), value);
    }
    Ok(())
}
