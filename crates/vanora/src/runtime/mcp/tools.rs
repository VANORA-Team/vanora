//! Tool, resource, and result projection helpers for MCP servers.

use std::{collections::HashSet, path::PathBuf};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::{
    MAX_MCP_OUTPUT_BYTES, MAX_TOOL_NAME_LENGTH, McpServerConfig, McpToolExposure,
    protocol::McpHttpStatusError,
};
use crate::runtime::{
    model::{PiImageContent, PiInputContent, ToolSpec},
    tools::ToolResult,
};

/// Configured exposure that may put at least one tool directly into the
/// first model request.
pub(super) fn server_may_expose_direct(config: &McpServerConfig) -> bool {
    config.exposure == Some(McpToolExposure::Direct)
        || config
            .tool_exposure
            .values()
            .any(|exposure| *exposure == McpToolExposure::Direct)
}

/// The exposure of one server tool: an exact `toolExposure` entry, otherwise
/// the first matching `*` pattern in configuration order, otherwise the
/// server-wide `exposure`.
pub(super) fn tool_exposure_for(config: &McpServerConfig, tool_name: &str) -> McpToolExposure {
    if let Some(exposure) = config.tool_exposure.get(tool_name) {
        return *exposure;
    }
    for (pattern, exposure) in &config.tool_exposure {
        if pattern.contains('*') && tool_pattern_matches(pattern, tool_name) {
            return *exposure;
        }
    }
    config.exposure.unwrap_or_default()
}

/// Pi treats `*` in a `toolExposure` key as matching any characters.
///
/// `*` matches zero or more characters other than `\n` (the default `.`
/// behavior of the regex this replaces); every other character is literal.
/// Byte-level matching is equivalent to character matching because both inputs
/// are valid UTF-8, so a literal can only line up on character boundaries.
pub(super) fn tool_pattern_matches(pattern: &str, tool_name: &str) -> bool {
    let name = tool_name.as_bytes();
    let pattern = pattern.as_bytes();
    let width = name.len() + 1;
    // Both DP rows live in one buffer: the row for the pattern prefix matched
    // so far and the row being filled for the next token. Rows alternate
    // between the halves, so a pattern costs no per-token allocation.
    let mut rows = vec![false; width * 2];
    {
        let (first, _) = rows.split_at_mut(width);
        first[0] = true;
    }
    // Whether the filled row is the buffer's low half; it flips with each token.
    let mut filled_is_low = true;
    for &token in pattern.iter() {
        let (low, high) = rows.split_at_mut(width);
        let (reachable, next) = if filled_is_low {
            (low, high)
        } else {
            (high, low)
        };
        filled_is_low = !filled_is_low;
        next.fill(false);
        if token == b'*' {
            let mut active = false;
            for index in 0..=name.len() {
                active |= reachable[index];
                next[index] = active;
                if name.get(index) == Some(&b'\n') {
                    active = false;
                }
            }
        } else {
            for index in 1..=name.len() {
                next[index] = reachable[index - 1] && name[index - 1] == token;
            }
        }
    }
    let (low, high) = rows.split_at_mut(width);
    let matched = if filled_is_low { low } else { high };
    matched[name.len()]
}

/// `mcp__<server>__<tool>` sanitized to `[A-Za-z0-9_]`. Names that do not fit in
/// 64 characters keep a stable SHA-256 prefix of their identity as a suffix. A
/// taken name also gets the hash suffix, so `a-b` and `a_b` never depend on list
/// order. Matches Pi's `createMcpToolName`.
pub(super) fn unique_tool_name(server: &str, tool: &str, used: &mut HashSet<String>) -> String {
    let base = format!("mcp__{}__{}", sanitize_name(server), sanitize_name(tool));
    if base.len() <= MAX_TOOL_NAME_LENGTH && used.insert(base.clone()) {
        return base;
    }
    let hash = sha256_prefix(server, tool);
    let keep = MAX_TOOL_NAME_LENGTH.saturating_sub(hash.len() + 1);
    let mut candidate = format!("{}_{}", truncate_chars(&base, keep), hash);
    let mut extra = 2usize;
    while !used.insert(candidate.clone()) {
        candidate = format!(
            "{}_{}",
            truncate_chars(&base, keep),
            &hash[..hash.len().min(4)]
        );
        candidate.push_str(&format!("{extra:x}"));
        extra = extra.saturating_add(1);
    }
    candidate
}

pub(super) fn sha256_prefix(server: &str, tool: &str) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;
    let digest = Sha256::digest(format!("{server}\0{tool}"));
    let mut hash = String::with_capacity(16);
    for byte in digest.iter().take(4) {
        let _ = write!(hash, "{byte:02x}");
    }
    hash
}

fn truncate_chars(value: &str, max_chars: usize) -> &str {
    value
        .char_indices()
        .nth(max_chars)
        .map_or(value, |(index, _)| &value[..index])
}

/// MCP servers may omit `type` or `properties`; every model tool API expects an
/// object schema with a properties map.
pub(super) fn normalize_mcp_input_schema(schema: &Value) -> Value {
    let mut object = schema.as_object().cloned().unwrap_or_default();
    object
        .entry("type".to_owned())
        .or_insert_with(|| Value::String("object".to_owned()));
    object
        .entry("properties".to_owned())
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    Value::Object(object)
}

/// Some providers reject an entire model request if a nested parameter has
/// an unsupported name. Examples and literal values contain data, not schemas.
pub(super) fn declarable_schema(schema: &Value) -> bool {
    match schema {
        Value::Array(items) => items.iter().all(declarable_schema),
        Value::Object(object) => object
            .iter()
            .all(|(key, value)| match (key.as_str(), value) {
                ("const" | "enum" | "default" | "examples", _) => true,
                ("properties", Value::Object(properties)) => {
                    properties.iter().all(|(name, property)| {
                        (1..=64).contains(&name.len())
                            && name.bytes().all(|byte| {
                                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')
                            })
                            && declarable_schema(property)
                    })
                }
                _ => declarable_schema(value),
            }),
        _ => true,
    }
}

pub(super) fn mcp_resource_tool_definitions() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "list_mcp_resources".to_owned(),
            description: "List resources offered by connected MCP servers. A named server returns one page with a continuation cursor. Without a server name the result aggregates pages from all visible resource servers. Aggregate results include resources from servers that succeeded and an errors list for servers that failed; listings are bounded to 1,000 pages per server. All-server results are limited to 1 MiB and include a continuation server/cursor if truncated.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string", "description": "MCP server name; omit to list resources from all visible servers."},
                    "cursor": {"type": "string", "description": "Pagination cursor returned by a previous server-specific listing."}
                },
                "additionalProperties": false
            }),
            constrained_sampling: None,
            execution_mode: None,
        },
        ToolSpec {
            name: "list_mcp_resource_templates".to_owned(),
            description: "List URI templates offered by connected MCP servers for resources that cannot be listed directly. A named server returns one page with a continuation cursor. Without a server name the result aggregates pages from all visible resource servers. Aggregate results include templates from servers that succeeded and an errors list for servers that failed; listings are bounded to 1,000 pages per server. All-server results are limited to 1 MiB and include a continuation server/cursor if truncated.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string", "description": "MCP server name; omit to list templates from all visible servers."},
                    "cursor": {"type": "string", "description": "Pagination cursor returned by a previous server-specific listing."}
                },
                "additionalProperties": false
            }),
            constrained_sampling: None,
            execution_mode: None,
        },
        ToolSpec {
            name: "read_mcp_resource".to_owned(),
            description: "Read a resource by its URI from the MCP server that listed it. Text is returned as text, images as image attachments, and other binary contents as temporary file paths.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string", "description": "MCP server name returned by list_mcp_resources."},
                    "uri": {"type": "string", "description": "Resource URI returned by list_mcp_resources."}
                },
                "required": ["server", "uri"],
                "additionalProperties": false
            }),
            constrained_sampling: None,
            execution_mode: None,
        },
    ]
}

pub(super) fn wider_resource_exposure(
    current: McpToolExposure,
    candidate: McpToolExposure,
) -> McpToolExposure {
    fn rank(exposure: McpToolExposure) -> u8 {
        match exposure {
            McpToolExposure::Direct => 3,
            McpToolExposure::Codemode => 2,
            McpToolExposure::Deferred => 1,
            McpToolExposure::Hidden => 0,
        }
    }

    if rank(candidate) > rank(current) {
        candidate
    } else {
        current
    }
}

pub(super) fn annotate_resource_server(item: &mut Value, server_name: &str) -> Result<()> {
    let object = item
        .as_object_mut()
        .context("MCP resource entry must be an object")?;
    object.insert("server".to_owned(), Value::String(server_name.to_owned()));
    Ok(())
}

pub(super) fn omit_resource_icons(item: &mut Value) {
    if let Some(object) = item.as_object_mut() {
        object.remove("icons");
    }
}

pub(super) fn is_mcp_app_resource(item: &Value) -> bool {
    let uri = item
        .get("uri")
        .or_else(|| item.get("uriTemplate"))
        .and_then(Value::as_str);
    if uri.is_some_and(|uri| uri.starts_with("ui://")) {
        return true;
    }
    item.get("mimeType")
        .and_then(Value::as_str)
        .is_some_and(|mime_type| {
            let mime_type = mime_type.to_ascii_lowercase();
            mime_type.starts_with("text/html") && mime_type.contains("profile=mcp-app")
        })
}

pub(super) fn is_retryable_resource_http_error(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<McpHttpStatusError>()
        .is_some_and(|error| {
            error.status == reqwest::StatusCode::REQUEST_TIMEOUT
                || error.status == reqwest::StatusCode::TOO_MANY_REQUESTS
                || error.status.is_server_error()
        })
}

pub(super) fn sanitize_name(value: &str) -> String {
    let sanitized = value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    if sanitized.is_empty() {
        "tool".to_owned()
    } else {
        sanitized
    }
}

pub(super) fn mcp_result_for_codemode(result: &Value) -> Value {
    let mut result = result.clone();
    if let Some(object) = result.as_object_mut() {
        object.remove("_meta");
    }
    result
}

pub(crate) async fn mcp_result_content(result: &Value) -> ToolResult {
    mcp_result_content_with_context(result, None).await
}

pub(crate) async fn mcp_result_content_for_tool(
    result: &Value,
    server: &str,
    tool: &str,
) -> ToolResult {
    mcp_result_content_with_context(result, Some((server, tool))).await
}

async fn mcp_result_content_with_context(
    result: &Value,
    context: Option<(&str, &str)>,
) -> ToolResult {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let mut text_parts = Vec::new();
    let mut image_values = Vec::new();
    let mut saved_binary = Vec::new();
    let content = result.get("content").and_then(Value::as_array);
    for block in content.into_iter().flatten() {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => push_mcp_text(
                &mut text_parts,
                block
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            ),
            Some("image") => image_values.push(block.clone()),
            Some("audio") => {
                let mime_type = block
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown MIME type");
                push_mcp_text(&mut text_parts, &format!("[audio {mime_type} omitted]"));
            }
            Some("resource_link") => {
                let name = block
                    .get("title")
                    .or_else(|| block.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("resource");
                let uri = block.get("uri").and_then(Value::as_str).unwrap_or_default();
                let mut details = Vec::new();
                if let Some(mime_type) = block.get("mimeType").and_then(Value::as_str) {
                    details.push(mime_type.to_owned());
                }
                if let Some(size) = block.get("size").and_then(Value::as_u64) {
                    details.push(format_mcp_size(size));
                }
                let details = if details.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", details.join(", "))
                };
                let description = block
                    .get("description")
                    .and_then(Value::as_str)
                    .map(|description| format!(": {description}"))
                    .unwrap_or_default();
                let read = match context {
                    Some((server, _)) => {
                        format!(". Available through read_mcp_resource (server \"{server}\")")
                    }
                    None => ". Available through read_mcp_resource".to_owned(),
                };
                push_mcp_text(
                    &mut text_parts,
                    &format!("[Resource {uri} \"{name}\"{details}{description}{read}]"),
                );
            }
            Some("resource") => {
                let Some(resource) = block.get("resource") else {
                    push_mcp_text(&mut text_parts, "[invalid MCP resource content]");
                    continue;
                };
                if let Some(text) = resource.get("text").and_then(Value::as_str) {
                    push_mcp_text(&mut text_parts, text);
                    continue;
                }

                let uri = resource
                    .get("uri")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown URI");
                let mime_type = resource.get("mimeType").and_then(Value::as_str);
                let blob = resource.get("blob").and_then(Value::as_str);
                if mime_type.is_some_and(|mime_type| mime_type.starts_with("image/"))
                    && let (Some(mime_type), Some(blob)) = (mime_type, blob)
                {
                    image_values.push(serde_json::json!({
                        "type": "image",
                        "mimeType": mime_type,
                        "data": blob,
                    }));
                } else if mime_type.is_some_and(mcp_is_text_mime_type)
                    && let Some(blob) = blob
                {
                    match STANDARD.decode(blob) {
                        Ok(bytes) => {
                            push_mcp_text(&mut text_parts, &String::from_utf8_lossy(&bytes))
                        }
                        Err(_) => push_mcp_text(
                            &mut text_parts,
                            &format!("[binary resource {uri} has invalid base64 data]"),
                        ),
                    }
                } else if let Some(blob) = blob {
                    match STANDARD.decode(blob) {
                        Ok(bytes) => {
                            let kind = format!(
                                "{}, {}",
                                mime_type.unwrap_or("unknown type"),
                                format_mcp_size(bytes.len() as u64)
                            );
                            match save_mcp_binary_resource(&bytes, uri) {
                                Ok(path) => {
                                    saved_binary.push(path.clone());
                                    push_mcp_text(
                                        &mut text_parts,
                                        &format!(
                                            "[Binary resource {uri} ({kind}) saved to {}]",
                                            path.display()
                                        ),
                                    );
                                }
                                Err(error) => push_mcp_text(
                                    &mut text_parts,
                                    &format!(
                                        "[Binary resource {uri} ({kind}) could not be saved: {error:#}]"
                                    ),
                                ),
                            }
                        }
                        Err(_) => push_mcp_text(
                            &mut text_parts,
                            &format!("[binary resource {uri} has invalid base64 data]"),
                        ),
                    }
                } else {
                    let kind = mime_type.unwrap_or("unknown type");
                    push_mcp_text(
                        &mut text_parts,
                        &format!("[binary resource {uri} ({kind}) omitted]"),
                    );
                }
            }
            Some(kind) => {
                push_mcp_text(
                    &mut text_parts,
                    &format!("[unsupported MCP content {kind}]"),
                );
            }
            None => push_mcp_text(&mut text_parts, "[unsupported MCP content]"),
        }
    }

    // Pi falls back to structuredContent only when the server supplied no content blocks.
    if content.is_none_or(|content| content.is_empty())
        && let Some(structured) = result.get("structuredContent")
    {
        text_parts.push(serde_json::to_string_pretty(structured).unwrap_or_default());
    }

    let mut is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let content_blocks = if image_values.is_empty() {
        Vec::new()
    } else {
        match crate::runtime::parse_image_contents(&image_values) {
            Ok(raw_images) => {
                match crate::runtime::normalize_raw_images_for_model(raw_images, None).await {
                    Ok(images) => images
                        .into_iter()
                        .map(|image| {
                            PiInputContent::Image(PiImageContent {
                                data: image.data,
                                mime_type: image.mime_type,
                            })
                        })
                        .collect(),
                    Err(error) => {
                        is_error = true;
                        push_mcp_text(
                            &mut text_parts,
                            &format!("[MCP image result omitted: {error:#}]"),
                        );
                        Vec::new()
                    }
                }
            }
            Err(error) => {
                is_error = true;
                push_mcp_text(
                    &mut text_parts,
                    &format!("[MCP image result omitted: {error:#}]"),
                );
                Vec::new()
            }
        }
    };

    if text_parts.is_empty() && content_blocks.is_empty() {
        text_parts.push(match context {
            Some((server, tool)) if is_error => {
                format!("MCP tool {server}/{tool} returned an error")
            }
            Some((server, tool)) => format!("MCP tool {server}/{tool} returned no content"),
            None if is_error => "MCP tool returned an error".to_owned(),
            None => "MCP tool returned no content".to_owned(),
        });
    }
    let text = text_parts.join("\n");
    let (text, truncation_details, full_output_path) = limit_mcp_output(text);
    let mut details = serde_json::Map::new();
    if let Some(structured) = result.get("structuredContent") {
        details.insert("structuredContent".to_owned(), structured.clone());
    }
    if let Some((server, tool)) = context {
        details.insert("server".to_owned(), Value::String(server.to_owned()));
        details.insert("tool".to_owned(), Value::String(tool.to_owned()));
    }
    if let Some(path) = full_output_path {
        details.insert(
            "fullOutputPath".to_owned(),
            Value::String(path.display().to_string()),
        );
    }
    if !saved_binary.is_empty() {
        details.insert(
            "savedResources".to_owned(),
            Value::Array(
                saved_binary
                    .into_iter()
                    .map(|path| Value::String(path.display().to_string()))
                    .collect(),
            ),
        );
    }
    if let Some(truncation_details) = truncation_details {
        details.insert("truncation".to_owned(), truncation_details);
    }
    let details = (!details.is_empty()).then_some(Value::Object(details));
    ToolResult {
        content: text,
        is_error,
        content_blocks,
        details,
        usage: None,
        ordered_content: None,
        codemode_value: None,
    }
}

pub(super) struct MiddleTruncation {
    pub(super) content: String,
    pub(super) total_bytes: usize,
    pub(super) total_lines: usize,
    pub(super) removed_chars: usize,
}

/// Keep the start and end of `text`, half of `max_bytes` each, and replace
/// the middle with a marker. Matches Pi's MCP result truncation.
pub(super) fn truncate_middle(text: &str, max_bytes: usize) -> Option<MiddleTruncation> {
    if text.len() <= max_bytes {
        return None;
    }
    let bytes = text.as_bytes();
    let is_boundary = |index: usize| index >= bytes.len() || (bytes[index] & 0xc0) != 0x80;
    let half = max_bytes / 2;
    let mut head_end = half;
    while head_end > 0 && !is_boundary(head_end) {
        head_end -= 1;
    }
    let tail_bytes = max_bytes - half;
    let mut tail_start = bytes.len().saturating_sub(tail_bytes);
    while tail_start < bytes.len() && !is_boundary(tail_start) {
        tail_start += 1;
    }
    let removed_chars = text[head_end..tail_start].chars().count();
    let total_lines = text.split('\n').count() - usize::from(text.ends_with('\n'));
    Some(MiddleTruncation {
        content: format!(
            "{}…{removed_chars} chars truncated…{}",
            &text[..head_end],
            &text[tail_start..]
        ),
        total_bytes: text.len(),
        total_lines,
        removed_chars,
    })
}

pub(super) fn limit_mcp_output(text: String) -> (String, Option<Value>, Option<PathBuf>) {
    let Some(truncation) = truncate_middle(&text, MAX_MCP_OUTPUT_BYTES) else {
        return (text, None, None);
    };
    let (where_text, full_output_path) = match save_mcp_full_output(&text) {
        Ok(path) => (
            format!(
                "\n\n[Full output: {} (supports offset/limit)]",
                path.display()
            ),
            Some(path),
        ),
        Err(error) => (
            format!("\n\n[Could not save the full output: {error:#}]"),
            None,
        ),
    };
    let tokens = truncation.total_bytes.div_ceil(4);
    let content = format!(
        "Warning: truncated output (original token count: {tokens})\nTotal output lines: {}\n\n{}{where_text}",
        truncation.total_lines, truncation.content
    );
    let details = json!({
        "truncated": true,
        "originalBytes": truncation.total_bytes,
        "originalLines": truncation.total_lines,
        "removedChars": truncation.removed_chars,
        "fullOutput": match full_output_path.as_ref() {
            Some(path) => json!({"available": true, "path": path.display().to_string()}),
            None => json!({"available": false, "reason": "could not save the full output"}),
        },
    });
    (content, Some(details), full_output_path)
}

fn save_mcp_full_output(text: &str) -> Result<PathBuf> {
    use std::io::Write as _;
    let mut file = tempfile::Builder::new()
        .prefix("vanora-mcp-output-")
        .suffix(".txt")
        .tempfile()
        .context("create MCP full-output file")?;
    file.write_all(text.as_bytes())
        .context("write MCP full-output file")?;
    let (file, path) = file.keep().context("retain MCP full-output file")?;
    drop(file);
    Ok(path)
}

fn save_mcp_binary_resource(bytes: &[u8], uri: &str) -> Result<PathBuf> {
    use std::io::Write as _;
    let extension = resource_extension(uri);
    let mut file = tempfile::Builder::new()
        .prefix("vanora-mcp-resource-")
        .suffix(&extension)
        .tempfile()
        .context("create MCP binary resource file")?;
    file.write_all(bytes)
        .context("write MCP binary resource file")?;
    let (file, path) = file.keep().context("retain MCP binary resource file")?;
    drop(file);
    Ok(path)
}

fn resource_extension(uri: &str) -> String {
    let path = uri
        .split(['?', '#'])
        .next()
        .unwrap_or(uri)
        .rsplit('/')
        .next()
        .unwrap_or_default();
    let extension = path.rsplit_once('.').map(|(_, extension)| extension);
    extension
        .filter(|extension| {
            (1..=8).contains(&extension.len())
                && extension
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric())
        })
        .map_or_else(|| ".bin".to_owned(), |extension| format!(".{extension}"))
}

fn format_mcp_size(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KiB", "MiB", "GiB"];
    let mut size = bytes as f64;
    let mut unit = 0usize;
    while size >= 1024.0 && unit + 1 < UNITS.len() {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}

fn push_mcp_text(parts: &mut Vec<String>, text: &str) {
    if !text.is_empty() {
        parts.push(text.to_owned());
    }
}

pub(crate) fn mcp_is_text_mime_type(mime_type: &str) -> bool {
    let mime_type = mime_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    mime_type.starts_with("text/")
        || mime_type == "application/json"
        || mime_type.ends_with("+json")
        || mime_type.ends_with("+xml")
}
