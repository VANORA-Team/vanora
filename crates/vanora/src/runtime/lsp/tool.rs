//! The `lsp` and `lsp_diagnostics` built-in tools.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::runtime::CancellationToken;
use crate::runtime::lsp::approval::StartGate;
use crate::runtime::lsp::position::PositionEncoding;
use crate::runtime::lsp::protocol::{Diagnostic, Position, Range};
use crate::runtime::lsp::server::WorkspaceLsp;
use crate::runtime::lsp::uri::uri_to_path;
use crate::runtime::tool_fs::{ToolPath, ToolWorkspace};
use crate::runtime::tools::ensure_target_not_protected;

const MAX_SOURCE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_LOCATION_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_DIAGNOSTIC_FILES: usize = 50;
const MAX_DIAGNOSTICS_PER_FILE: usize = 100;
const MAX_HOVER_BYTES: usize = 16 * 1024;
const MAX_MESSAGE_BYTES: usize = 4 * 1024;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NavigationInput {
    operation: String,
    path: String,
    #[serde(default)]
    line: Option<u32>,
    #[serde(default)]
    character: Option<u32>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    include_declaration: Option<bool>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DiagnosticsInput {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    paths: Option<Vec<String>>,
    #[serde(default)]
    severity: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Operation {
    Definition,
    References,
    Hover,
    DocumentSymbols,
    WorkspaceSymbols,
}

impl Operation {
    fn parse(value: &str) -> Result<Self> {
        match value {
            "definition" => Ok(Self::Definition),
            "references" => Ok(Self::References),
            "hover" => Ok(Self::Hover),
            "document_symbols" => Ok(Self::DocumentSymbols),
            "workspace_symbols" => Ok(Self::WorkspaceSymbols),
            other => bail!(
                "unknown lsp operation {other:?}; expected definition, references, hover, document_symbols, or workspace_symbols"
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SeverityFilter {
    Errors,
    Warnings,
    All,
}

impl SeverityFilter {
    fn parse(value: Option<&str>) -> Result<Self> {
        match value.unwrap_or("warnings") {
            "errors" => Ok(Self::Errors),
            "warnings" => Ok(Self::Warnings),
            "all" => Ok(Self::All),
            other => bail!("severity must be errors, warnings, or all (got {other:?})"),
        }
    }

    fn allows(self, severity: u32) -> bool {
        match self {
            Self::Errors => severity == 1,
            Self::Warnings => severity <= 2,
            Self::All => true,
        }
    }
}

pub(crate) async fn execute_navigation(
    input: &Value,
    workspace: &ToolWorkspace,
    cancellation: &CancellationToken,
    gate: &StartGate<'_>,
) -> Result<String> {
    let input: NavigationInput =
        serde_json::from_value(input.clone()).context("invalid lsp arguments")?;
    check_cancelled(cancellation)?;
    let operation = Operation::parse(&input.operation)?;
    let lsp = workspace
        .lsp()
        .ok_or_else(|| anyhow::anyhow!("the lsp tool requires a local workspace"))?;
    let timeout = resolve_timeout(lsp, input.timeout_ms)?;
    let limit = input.limit.unwrap_or(100);
    if limit == 0 || limit > 1000 {
        bail!("limit must be between 1 and 1000");
    }
    let (path, text) = prepare_file(workspace, &input.path).await?;
    let server = lsp.server_for(&path, timeout, cancellation, gate).await?;
    let (uri, _version) = server
        .ensure_document(&path, &text, timeout, cancellation)
        .await?;
    server.wait_until_ready(timeout, cancellation).await?;

    match operation {
        Operation::Definition => {
            let position = position_from_input(&input, &text, server.encoding())?;
            let value = server
                .request(
                    "textDocument/definition",
                    json!({"textDocument": {"uri": uri}, "position": position}),
                    timeout,
                    cancellation,
                )
                .await?;
            let locations = dedupe_locations(parse_locations(&value)?);
            Ok(format_locations(
                &locations,
                workspace,
                server.encoding(),
                limit,
                "No definition found.",
            ))
        }
        Operation::References => {
            let position = position_from_input(&input, &text, server.encoding())?;
            let value = server.request(
                "textDocument/references",
                json!({
                    "textDocument": {"uri": uri},
                    "position": position,
                    "context": {"includeDeclaration": input.include_declaration.unwrap_or(false)}
                }),
                timeout,
                cancellation,
            )
            .await?;
            let locations = dedupe_locations(parse_locations(&value)?);
            Ok(format_locations(
                &locations,
                workspace,
                server.encoding(),
                limit,
                "No references found.",
            ))
        }
        Operation::Hover => {
            let position = position_from_input(&input, &text, server.encoding())?;
            let value = server
                .request(
                    "textDocument/hover",
                    json!({"textDocument": {"uri": uri}, "position": position}),
                    timeout,
                    cancellation,
                )
                .await?;
            Ok(render_hover(&value))
        }
        Operation::DocumentSymbols => {
            let value = server
                .request(
                    "textDocument/documentSymbol",
                    json!({"textDocument": {"uri": uri}}),
                    timeout,
                    cancellation,
                )
                .await?;
            Ok(render_document_symbols(
                &value,
                &text,
                workspace,
                server.encoding(),
                limit,
            ))
        }
        Operation::WorkspaceSymbols => {
            let query = input
                .query
                .as_deref()
                .map(str::trim)
                .filter(|query| !query.is_empty())
                .ok_or_else(|| anyhow::anyhow!("workspace_symbols requires a non-empty `query`"))?;
            let value = server
                .request(
                    "workspace/symbol",
                    json!({"query": query}),
                    timeout,
                    cancellation,
                )
                .await?;
            Ok(render_workspace_symbols(
                &value,
                workspace,
                server.encoding(),
                limit,
            ))
        }
    }
}

pub(crate) async fn execute_diagnostics(
    input: &Value,
    workspace: &ToolWorkspace,
    cancellation: &CancellationToken,
    gate: &StartGate<'_>,
) -> Result<String> {
    let input: DiagnosticsInput =
        serde_json::from_value(input.clone()).context("invalid lsp_diagnostics arguments")?;
    let lsp = workspace
        .lsp()
        .ok_or_else(|| anyhow::anyhow!("the lsp_diagnostics tool requires a local workspace"))?;
    let timeout = resolve_timeout(lsp, input.timeout_ms)?;
    let severity = SeverityFilter::parse(input.severity.as_deref())?;
    let paths = match (input.path, input.paths) {
        (Some(path), None) => vec![path],
        (None, Some(paths)) if !paths.is_empty() => paths,
        (None, Some(_)) => bail!("`paths` must not be empty"),
        (Some(_), Some(_)) => bail!("provide either `path` or `paths`, not both"),
        (None, None) => bail!("lsp_diagnostics requires `path` or `paths`"),
    };
    if paths.len() > MAX_DIAGNOSTIC_FILES {
        bail!("lsp_diagnostics accepts at most {MAX_DIAGNOSTIC_FILES} files per call");
    }

    let mut sections = Vec::new();
    let mut failures = 0;
    for input in paths {
        check_cancelled(cancellation)?;
        let (path, text) = match prepare_file(workspace, &input).await {
            Ok(prepared) => prepared,
            Err(error) => {
                sections.push(format!("{input}: error: {error:#}"));
                failures += 1;
                continue;
            }
        };
        let server = match lsp.server_for(&path, timeout, cancellation, gate).await {
            Ok(server) => server,
            Err(error) => {
                sections.push(format!(
                    "{}: error: {error:#}",
                    display_file(workspace, &path)
                ));
                failures += 1;
                continue;
            }
        };
        if let Err(error) = server
            .ensure_document(&path, &text, timeout, cancellation)
            .await
        {
            sections.push(format!(
                "{}: error: {error:#}",
                display_file(workspace, &path)
            ));
            failures += 1;
            continue;
        }
        if let Err(error) = server.wait_until_ready(timeout, cancellation).await {
            sections.push(format!(
                "{}: error: {error:#}",
                display_file(workspace, &path)
            ));
            failures += 1;
            continue;
        }
        match server
            .diagnostics(&path, &text, timeout, cancellation)
            .await
        {
            Ok(diagnostics) => {
                sections.push(render_diagnostics(
                    &display_file(workspace, &path),
                    &text,
                    server.encoding(),
                    &diagnostics,
                    severity,
                ));
            }
            Err(error) => {
                sections.push(format!(
                    "{}: error: {error:#}",
                    display_file(workspace, &path)
                ));
                failures += 1;
            }
        }
    }
    if failures == sections.len() {
        bail!("{}", sections.join("\n\n"));
    }
    Ok(sections.join("\n\n"))
}

fn display_file(workspace: &ToolWorkspace, path: &Path) -> String {
    workspace.file_system.display_path(
        &workspace.root,
        &ToolPath::new(path.to_string_lossy().into_owned()),
    )
}

fn resolve_timeout(lsp: &WorkspaceLsp, override_ms: Option<u64>) -> Result<Duration> {
    match override_ms {
        None => Ok(lsp.timeout()),
        Some(ms) if (1_000..=120_000).contains(&ms) => Ok(Duration::from_millis(ms)),
        Some(ms) => bail!("timeoutMs must be between 1000 and 120000 (got {ms})"),
    }
}

fn check_cancelled(cancellation: &CancellationToken) -> Result<()> {
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }
    Ok(())
}

async fn prepare_file(workspace: &ToolWorkspace, input: &str) -> Result<(PathBuf, String)> {
    let tool_path = workspace.resolve_for_read(input).await?;
    // A symlink or aliased path can resolve inside the workspace to a
    // protected `.env` or `.git` target; the request string alone cannot show
    // that, so the resolved path is checked before the file is read.
    ensure_target_not_protected(&tool_path)?;
    let Some(path) = workspace.file_system.local_path(&tool_path) else {
        bail!("the lsp tools require a local workspace");
    };
    let display = workspace
        .file_system
        .display_path(&workspace.root, &tool_path);
    let metadata = tokio::fs::metadata(&path)
        .await
        .with_context(|| format!("read {display}"))?;
    if !metadata.is_file() {
        bail!("{display} is not a file");
    }
    if metadata.len() > MAX_SOURCE_BYTES {
        bail!("{display} is larger than 8 MiB; the lsp tools only read source files");
    }
    let bytes = tokio::fs::read(&path)
        .await
        .with_context(|| format!("read {display}"))?;
    let text =
        String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("{display} is not valid UTF-8"))?;
    Ok((path, text))
}

fn position_from_input(
    input: &NavigationInput,
    text: &str,
    encoding: PositionEncoding,
) -> Result<Position> {
    let line = input
        .line
        .ok_or_else(|| anyhow::anyhow!("{} requires `line` and `character`", input.operation))?;
    let character = input
        .character
        .ok_or_else(|| anyhow::anyhow!("{} requires `line` and `character`", input.operation))?;
    encoding.encode_position(text, line, character)
}

#[derive(Clone, Debug)]
struct ResolvedLocation {
    uri: String,
    range: Range,
}

fn parse_locations(value: &Value) -> Result<Vec<ResolvedLocation>> {
    let entries: Vec<&Value> = match value {
        Value::Null => return Ok(Vec::new()),
        Value::Array(entries) => entries.iter().collect(),
        Value::Object(_) => vec![value],
        _ => bail!("unexpected LSP location result"),
    };
    let mut locations = Vec::new();
    for entry in entries {
        if let Some(uri) = entry.get("targetUri").and_then(Value::as_str) {
            let range = entry
                .get("targetSelectionRange")
                .or_else(|| entry.get("targetRange"))
                .cloned()
                .unwrap_or(Value::Null);
            if let Ok(range) = serde_json::from_value::<Range>(range) {
                locations.push(ResolvedLocation {
                    uri: uri.to_owned(),
                    range,
                });
            }
            continue;
        }
        if let Some(uri) = entry.get("uri").and_then(Value::as_str)
            && let Ok(range) =
                serde_json::from_value::<Range>(entry.get("range").cloned().unwrap_or(Value::Null))
        {
            locations.push(ResolvedLocation {
                uri: uri.to_owned(),
                range,
            });
        }
    }
    Ok(locations)
}

fn dedupe_locations(mut locations: Vec<ResolvedLocation>) -> Vec<ResolvedLocation> {
    locations.sort_by(|left, right| {
        (
            left.uri.as_str(),
            left.range.start.line,
            left.range.start.character,
        )
            .cmp(&(
                right.uri.as_str(),
                right.range.start.line,
                right.range.start.character,
            ))
    });
    locations.dedup_by(|left, right| {
        left.uri == right.uri
            && left.range.start.line == right.range.start.line
            && left.range.start.character == right.range.start.character
    });
    locations
}

fn format_locations(
    locations: &[ResolvedLocation],
    workspace: &ToolWorkspace,
    encoding: PositionEncoding,
    limit: usize,
    empty: &str,
) -> String {
    if locations.is_empty() {
        return empty.to_owned();
    }
    let mut cache = HashMap::new();
    let mut lines: Vec<String> = locations
        .iter()
        .take(limit)
        .map(|location| format_location(location, workspace, encoding, &mut cache))
        .collect();
    let omitted = locations.len().saturating_sub(limit);
    if omitted > 0 {
        lines.push(format!("[{omitted} more results not shown]"));
    }
    lines.join("\n")
}

fn format_location(
    location: &ResolvedLocation,
    workspace: &ToolWorkspace,
    encoding: PositionEncoding,
    cache: &mut HashMap<PathBuf, Option<String>>,
) -> String {
    let Ok(path) = uri_to_path(&location.uri) else {
        return format!(
            "{}:{}:{}",
            location.uri,
            location.range.start.line.saturating_add(1),
            location.range.start.character.saturating_add(1)
        );
    };
    let display = display_file(workspace, &path);
    let text = cache
        .entry(path.clone())
        .or_insert_with(|| read_text_for_positions(&path));
    let character = text
        .as_deref()
        .and_then(|text| encoding.decode_position(text, &location.range.start))
        .map(|(_, character)| character)
        .unwrap_or(location.range.start.character.saturating_add(1));
    format!(
        "{display}:{}:{character}",
        location.range.start.line.saturating_add(1)
    )
}

fn read_text_for_positions(path: &Path) -> Option<String> {
    // A server-supplied location is display-only, but it still reads file
    // contents, so it follows the same protected-path rule as the read tool,
    // including canonicalizing symlinks before checking and reading.
    if crate::runtime::permissions::is_protected_path(path) {
        return None;
    }
    let canonical = std::fs::canonicalize(path).ok()?;
    if crate::runtime::permissions::is_protected_path(&canonical) {
        return None;
    }
    let metadata = std::fs::metadata(&canonical).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_LOCATION_FILE_BYTES {
        return None;
    }
    std::fs::read_to_string(&canonical).ok()
}

fn render_hover(value: &Value) -> String {
    if value.is_null() {
        return "No hover information.".to_owned();
    }
    let contents = value.get("contents").unwrap_or(value);
    let text = render_markup(contents);
    let text = text.trim();
    if text.is_empty() {
        "No hover information.".to_owned()
    } else {
        limit_text(text, MAX_HOVER_BYTES)
    }
}

fn render_markup(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .map(render_markup)
            .collect::<Vec<_>>()
            .join("\n\n"),
        Value::Object(object) => {
            if let Some(text) = object.get("value") {
                let text = text.as_str().unwrap_or_default();
                if let Some(language) = object.get("language").and_then(Value::as_str) {
                    format!("```{language}\n{text}\n```")
                } else {
                    text.to_owned()
                }
            } else if let Some(text) = object.get("text") {
                text.as_str().unwrap_or_default().to_owned()
            } else {
                serde_json::to_string_pretty(value).unwrap_or_default()
            }
        }
        _ => String::new(),
    }
}

fn limit_text(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[content truncated]", &text[..end])
}

fn render_document_symbols(
    value: &Value,
    text: &str,
    workspace: &ToolWorkspace,
    encoding: PositionEncoding,
    limit: usize,
) -> String {
    let items = value.as_array().cloned().unwrap_or_default();
    if items.is_empty() {
        return "No symbols found.".to_owned();
    }
    let total = items.iter().map(count_document_symbols).sum::<usize>();
    let mut cache = HashMap::new();
    let mut lines = Vec::new();
    for item in &items {
        if item.get("location").is_some() && item.get("range").is_none() {
            lines.push(render_symbol_information(
                item, workspace, encoding, &mut cache,
            ));
        } else {
            walk_document_symbol(item, text, encoding, 0, limit, &mut lines);
        }
        if lines.len() >= limit {
            break;
        }
    }
    if lines.is_empty() {
        return "No symbols found.".to_owned();
    }
    if lines.len() > limit {
        lines.truncate(limit);
    }
    if total > lines.len() {
        lines.push("[more symbols not shown]".to_owned());
    }
    lines.join("\n")
}

fn count_document_symbols(item: &Value) -> usize {
    1 + item
        .get("children")
        .and_then(Value::as_array)
        .map(|children| children.iter().map(count_document_symbols).sum())
        .unwrap_or(0)
}

fn walk_document_symbol(
    item: &Value,
    text: &str,
    encoding: PositionEncoding,
    depth: usize,
    limit: usize,
    lines: &mut Vec<String>,
) {
    if lines.len() >= limit {
        return;
    }
    let name = item
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("<unnamed>");
    let kind = symbol_kind(item.get("kind").and_then(Value::as_u64).unwrap_or(0));
    let detail = item.get("detail").and_then(Value::as_str).unwrap_or("");
    let start = item
        .get("selectionRange")
        .or_else(|| item.get("range"))
        .and_then(|range| range.get("start"))
        .cloned()
        .and_then(|start| serde_json::from_value::<Position>(start).ok());
    let location = start
        .and_then(|position| encoding.decode_position(text, &position))
        .map(|(line, character)| format!(" ({line}:{character})"))
        .unwrap_or_default();
    let detail = if detail.is_empty() {
        String::new()
    } else {
        format!(" — {detail}")
    };
    lines.push(format!(
        "{}{kind} {name}{detail}{location}",
        "  ".repeat(depth)
    ));
    if let Some(children) = item.get("children").and_then(Value::as_array) {
        for child in children {
            walk_document_symbol(child, text, encoding, depth + 1, limit, lines);
        }
    }
}

fn render_symbol_information(
    item: &Value,
    workspace: &ToolWorkspace,
    encoding: PositionEncoding,
    cache: &mut HashMap<PathBuf, Option<String>>,
) -> String {
    let name = item
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("<unnamed>");
    let kind = symbol_kind(item.get("kind").and_then(Value::as_u64).unwrap_or(0));
    let location = item
        .get("location")
        .and_then(|location| format_symbol_location(location, workspace, encoding, cache))
        .unwrap_or_default();
    if location.is_empty() {
        format!("{kind} {name}")
    } else {
        format!("{location}: {kind} {name}")
    }
}

fn render_workspace_symbols(
    value: &Value,
    workspace: &ToolWorkspace,
    encoding: PositionEncoding,
    limit: usize,
) -> String {
    let items = value.as_array().cloned().unwrap_or_default();
    if items.is_empty() {
        return "No workspace symbols matched.".to_owned();
    }
    let mut cache = HashMap::new();
    let mut lines: Vec<String> = items
        .iter()
        .take(limit)
        .map(|item| {
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("<unnamed>");
            let kind = symbol_kind(item.get("kind").and_then(Value::as_u64).unwrap_or(0));
            let container = item
                .get("containerName")
                .and_then(Value::as_str)
                .filter(|container| !container.is_empty())
                .map(|container| format!(" ({container})"))
                .unwrap_or_default();
            let location = item
                .get("location")
                .and_then(|location| {
                    format_symbol_location(location, workspace, encoding, &mut cache)
                })
                .unwrap_or_default();
            if location.is_empty() {
                format!("{kind} {name}{container}")
            } else {
                format!("{location}: {kind} {name}{container}")
            }
        })
        .collect();
    let omitted = items.len().saturating_sub(limit);
    if omitted > 0 {
        lines.push(format!("[{omitted} more symbols not shown]"));
    }
    lines.join("\n")
}

fn format_symbol_location(
    location: &Value,
    workspace: &ToolWorkspace,
    encoding: PositionEncoding,
    cache: &mut HashMap<PathBuf, Option<String>>,
) -> Option<String> {
    let uri = location.get("uri").and_then(Value::as_str)?;
    let path = uri_to_path(uri).ok()?;
    let display = display_file(workspace, &path);
    let Some(range) = location.get("range").cloned() else {
        return Some(display);
    };
    let range: Range = serde_json::from_value(range).ok()?;
    let text = cache
        .entry(path.clone())
        .or_insert_with(|| read_text_for_positions(&path));
    let character = text
        .as_deref()
        .and_then(|text| encoding.decode_position(text, &range.start))
        .map(|(_, character)| character)
        .unwrap_or(range.start.character.saturating_add(1));
    Some(format!(
        "{display}:{}:{character}",
        range.start.line.saturating_add(1)
    ))
}

fn render_diagnostics(
    display: &str,
    text: &str,
    encoding: PositionEncoding,
    diagnostics: &[Diagnostic],
    severity: SeverityFilter,
) -> String {
    let mut filtered: Vec<&Diagnostic> = diagnostics
        .iter()
        .filter(|diagnostic| severity.allows(diagnostic.severity.unwrap_or(1)))
        .collect();
    if filtered.is_empty() {
        return format!("{display}: no diagnostics");
    }
    filtered.sort_by_key(|diagnostic| {
        (
            diagnostic.range.start.line,
            diagnostic.range.start.character,
            diagnostic.severity.unwrap_or(1),
        )
    });
    let total = filtered.len();
    let mut lines = vec![format!("{display} ({total} diagnostics)")];
    for diagnostic in filtered.iter().take(MAX_DIAGNOSTICS_PER_FILE) {
        let (line, character) = encoding
            .decode_position(text, &diagnostic.range.start)
            .unwrap_or((
                diagnostic.range.start.line.saturating_add(1),
                diagnostic.range.start.character.saturating_add(1),
            ));
        let message = limit_text(
            &diagnostic
                .message
                .replace("\r\n", "\n")
                .replace('\n', "\n    "),
            MAX_MESSAGE_BYTES,
        );
        let source = diagnostic
            .source
            .as_deref()
            .map(|source| format!(" [{source}]"))
            .unwrap_or_default();
        lines.push(format!(
            "{display}:{line}:{character}: {}: {message}{source}",
            severity_name(diagnostic.severity.unwrap_or(1))
        ));
    }
    if total > MAX_DIAGNOSTICS_PER_FILE {
        lines.push(format!(
            "[{} more diagnostics not shown]",
            total - MAX_DIAGNOSTICS_PER_FILE
        ));
    }
    lines.join("\n")
}

fn severity_name(severity: u32) -> &'static str {
    match severity {
        1 => "error",
        2 => "warning",
        3 => "info",
        4 => "hint",
        _ => "diagnostic",
    }
}

fn symbol_kind(kind: u64) -> &'static str {
    match kind {
        1 => "File",
        2 => "Module",
        3 => "Namespace",
        4 => "Package",
        5 => "Class",
        6 => "Method",
        7 => "Property",
        8 => "Field",
        9 => "Constructor",
        10 => "Enum",
        11 => "Interface",
        12 => "Function",
        13 => "Variable",
        14 => "Constant",
        15 => "String",
        16 => "Number",
        17 => "Boolean",
        18 => "Array",
        19 => "Object",
        20 => "Key",
        21 => "Null",
        22 => "EnumMember",
        23 => "Struct",
        24 => "Event",
        25 => "Operator",
        26 => "TypeParameter",
        _ => "Symbol",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::lsp::uri::path_to_uri;
    use crate::runtime::permissions::{
        ApprovalPolicy, PermissionAxes, PermissionPreset, PermissionRules, SandboxMode,
        SessionPermissions,
    };
    use std::fs;

    /// A full-access session, whose language servers start without an
    /// approval, as these tests' servers did before the approval existed.
    fn unconfined() -> SessionPermissions {
        SessionPermissions::new(
            PermissionPreset::FullAccess,
            PermissionRules::empty(),
            false,
        )
    }

    fn workspace(root: &Path) -> ToolWorkspace {
        ToolWorkspace::local(root).unwrap()
    }

    #[test]
    fn parses_locations_and_location_links() {
        let value = json!([
            {"uri": "file:///work/a.rs", "range": {"start": {"line": 2, "character": 4}, "end": {"line": 2, "character": 7}}},
            {"targetUri": "file:///work/b.rs", "targetRange": {"start": {"line": 0, "character": 0}, "end": {"line": 1, "character": 0}}, "targetSelectionRange": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 6}}}
        ]);
        let locations = parse_locations(&value).unwrap();
        assert_eq!(locations.len(), 2);
        assert_eq!(locations[1].range.start.character, 3);
    }

    #[test]
    fn position_reads_skip_protected_paths() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join(".git")).unwrap();
        fs::write(root.path().join(".env"), "SECRET=1\n").unwrap();
        fs::write(root.path().join(".git/config"), "[core]\n").unwrap();
        fs::write(root.path().join("notes.txt"), "hello\n").unwrap();
        assert_eq!(read_text_for_positions(&root.path().join(".env")), None);
        assert_eq!(
            read_text_for_positions(&root.path().join(".git/config")),
            None
        );
        assert_eq!(
            read_text_for_positions(&root.path().join("notes.txt")),
            Some("hello\n".to_owned())
        );
    }

    #[test]
    fn formats_workspace_relative_locations() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/lib.rs"), "// 😀\nfn add() {}\n").unwrap();
        let workspace = workspace(&root);
        let uri = path_to_uri(&root.join("src/lib.rs")).unwrap();
        let locations = vec![ResolvedLocation {
            uri,
            range: Range {
                start: Position {
                    line: 1,
                    character: 3,
                },
                end: Position {
                    line: 1,
                    character: 6,
                },
            },
        }];
        let formatted =
            format_locations(&locations, &workspace, PositionEncoding::Utf16, 10, "none");
        assert_eq!(formatted, "src/lib.rs:2:4");
    }

    #[test]
    fn renders_hover_markup() {
        let hover = json!({
            "contents": {"kind": "markdown", "value": "```rust\nfn add(a: i32) -> i32\n```"}
        });
        assert!(render_hover(&hover).contains("fn add"));
        assert_eq!(render_hover(&Value::Null), "No hover information.");
    }

    #[test]
    fn renders_symbol_trees() {
        let value = json!([
            {
                "name": "add",
                "kind": 12,
                "detail": "fn(i32, i32) -> i32",
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 2, "character": 1}},
                "selectionRange": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 6}},
                "children": [
                    {
                        "name": "a",
                        "kind": 13,
                        "range": {"start": {"line": 0, "character": 7}, "end": {"line": 0, "character": 8}},
                        "selectionRange": {"start": {"line": 0, "character": 7}, "end": {"line": 0, "character": 8}}
                    }
                ]
            }
        ]);
        let root = tempfile::tempdir().unwrap();
        let workspace = workspace(root.path());
        let rendered = render_document_symbols(
            &value,
            "fn add(a: i32) {}",
            &workspace,
            PositionEncoding::Utf16,
            10,
        );
        assert!(rendered.contains("Function add"));
        assert!(rendered.contains("  Variable a"));
    }

    #[test]
    fn filters_and_formats_diagnostics() {
        let diagnostics = vec![
            Diagnostic {
                range: Range {
                    start: Position {
                        line: 0,
                        character: 4,
                    },
                    end: Position {
                        line: 0,
                        character: 5,
                    },
                },
                severity: Some(1),
                source: Some("rust-analyzer".to_owned()),
                message: "mismatched types".to_owned(),
            },
            Diagnostic {
                range: Range {
                    start: Position {
                        line: 1,
                        character: 0,
                    },
                    end: Position {
                        line: 1,
                        character: 1,
                    },
                },
                severity: Some(4),
                source: None,
                message: "unused".to_owned(),
            },
        ];
        let rendered = render_diagnostics(
            "src/lib.rs",
            "line one\nline two\n",
            PositionEncoding::Utf16,
            &diagnostics,
            SeverityFilter::Warnings,
        );
        assert!(rendered.contains("src/lib.rs (1 diagnostics)"));
        assert!(rendered.contains("src/lib.rs:1:5: error: mismatched types"));
        assert!(!rendered.contains("unused"));
        let all = render_diagnostics(
            "src/lib.rs",
            "line one\nline two\n",
            PositionEncoding::Utf16,
            &diagnostics,
            SeverityFilter::All,
        );
        assert!(all.contains("hint: unused"));
    }

    #[test]
    fn position_arguments_are_required_and_positive() {
        let input = NavigationInput {
            operation: "definition".to_owned(),
            path: "a.rs".to_owned(),
            line: None,
            character: None,
            query: None,
            include_declaration: None,
            limit: None,
            timeout_ms: None,
        };
        assert!(position_from_input(&input, "", PositionEncoding::Utf16).is_err());
        let input = NavigationInput {
            operation: "definition".to_owned(),
            path: "a.rs".to_owned(),
            line: Some(0),
            character: Some(1),
            query: None,
            include_declaration: None,
            limit: None,
            timeout_ms: None,
        };
        assert!(position_from_input(&input, "", PositionEncoding::Utf16).is_err());
    }

    #[tokio::test]
    async fn diagnostics_requires_one_selector() {
        let root = tempfile::tempdir().unwrap();
        let workspace = workspace(root.path());
        let cancellation = CancellationToken::new();
        let error = execute_diagnostics(
            &json!({}),
            &workspace,
            &cancellation,
            &StartGate::new(&unconfined(), None),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("requires `path` or `paths`"));
        let error = execute_diagnostics(
            &json!({"path": "a.rs", "paths": ["a.rs"]}),
            &workspace,
            &cancellation,
            &StartGate::new(&unconfined(), None),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("either"));
    }

    fn sandboxed(approval: ApprovalPolicy) -> SessionPermissions {
        SessionPermissions::from_axes(
            PermissionAxes::new(SandboxMode::WorkspaceWrite, approval),
            PermissionRules::empty(),
            true,
        )
    }

    #[tokio::test]
    async fn a_sandboxed_session_asks_before_a_server_starts() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("main.rs"), "fn main() {}\n").unwrap();
        let workspace = workspace(root.path());
        let cancellation = CancellationToken::new();
        let input = json!({"operation": "document_symbols", "path": "main.rs"});
        // Nothing can answer, so the start is refused before anything runs:
        // rust-analyzer need not be installed for this.
        let error = execute_navigation(
            &input,
            &workspace,
            &cancellation,
            &StartGate::new(&sandboxed(ApprovalPolicy::OnRequest), None),
        )
        .await
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("needs approval to start"),
            "{error:#}"
        );
        let error = execute_navigation(
            &input,
            &workspace,
            &cancellation,
            &StartGate::new(&sandboxed(ApprovalPolicy::Never), None),
        )
        .await
        .unwrap_err();
        assert!(format!("{error:#}").contains("cannot start"), "{error:#}");
    }

    #[tokio::test]
    async fn allowing_a_server_for_the_session_asks_once() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("x.lua"), "return 1\n").unwrap();
        let workspace = workspace(root.path());
        let cancellation = CancellationToken::new();
        let (client, mut receiver) = crate::runtime::InteractionClient::channel();
        let prompts = tokio::spawn(async move {
            let mut prompts = 0;
            while let Some(event) = receiver.recv().await {
                if let crate::runtime::InteractionEvent::Request(request) = event {
                    prompts += 1;
                    request
                        .respond(crate::runtime::InteractionResponse::Permission(
                            crate::runtime::PermissionDecision::AllowSession,
                        ))
                        .unwrap();
                }
            }
            prompts
        });
        let permissions = sandboxed(ApprovalPolicy::OnRequest);
        let gate = StartGate::new(&permissions, Some(&client));
        // Whether or not lua-language-server is installed, the second call
        // starts (or reuses) the same server without asking again.
        for _ in 0..2 {
            let _ =
                execute_diagnostics(&json!({"path": "x.lua"}), &workspace, &cancellation, &gate)
                    .await;
        }
        // The prompt task ends once the last client is gone.
        drop(client);
        drop(workspace);
        assert_eq!(prompts.await.unwrap(), 1);
    }

    #[tokio::test]
    async fn unsupported_extension_fails_without_starting_a_server() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("notes.txt"), "hello").unwrap();
        let workspace = workspace(root.path());
        let cancellation = CancellationToken::new();
        let error = execute_diagnostics(
            &json!({"path": "notes.txt"}),
            &workspace,
            &cancellation,
            &StartGate::new(&unconfined(), None),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("no LSP server is configured"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn prepare_file_rejects_symlinked_protected_targets() -> Result<()> {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap().join("workspace");
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(root.join(".env"), "SECRET=1\n").unwrap();
        fs::write(root.join("notes.txt"), "hello\n").unwrap();
        symlink(".env", root.join("evil")).unwrap();
        symlink(".git", root.join("gitsym")).unwrap();

        let workspace = workspace(&root);
        // Full access is the strictest bypass attempt: protected paths stay
        // denied whatever the axes allow.
        workspace.set_file_access(true, true);

        for path in ["evil", "gitsym/HEAD"] {
            let error = prepare_file(&workspace, path)
                .await
                .err()
                .unwrap_or_else(|| panic!("lsp must refuse the protected target {path}"));
            assert!(
                error
                    .to_string()
                    .contains("path is protected by permission policy"),
                "{path}: {error}"
            );
        }
        let (_, text) = prepare_file(&workspace, "notes.txt").await?;
        assert_eq!(text, "hello\n");
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires rust-analyzer on PATH"]
    async fn rust_analyzer_end_to_end() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("src")).unwrap();
        fs::write(
            root.path().join("Cargo.toml"),
            "[package]\nname = \"lsp_fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        let source =
            "fn add(a: i32, b: i32) -> i32 { a + b }\nfn main() { let _: u32 = add(1, 2); }\n";
        fs::write(root.path().join("src/main.rs"), source).unwrap();
        let workspace = workspace(root.path());
        let cancellation = CancellationToken::new();
        let column = source.lines().nth(1).unwrap().find("add").unwrap() as u32 + 1;
        let base =
            json!({"path": "src/main.rs", "line": 2, "character": column, "timeoutMs": 60000});

        let definition = execute_navigation(
            &merge(base.clone(), json!({"operation": "definition"})),
            &workspace,
            &cancellation,
            &StartGate::new(&unconfined(), None),
        )
        .await
        .unwrap();
        assert!(definition.contains("src/main.rs:1:"), "{definition}");

        let references = execute_navigation(
            &merge(base.clone(), json!({"operation": "references"})),
            &workspace,
            &cancellation,
            &StartGate::new(&unconfined(), None),
        )
        .await
        .unwrap();
        assert!(references.contains("src/main.rs:2:"), "{references}");

        let hover = execute_navigation(
            &merge(base.clone(), json!({"operation": "hover"})),
            &workspace,
            &cancellation,
            &StartGate::new(&unconfined(), None),
        )
        .await
        .unwrap();
        assert!(hover.contains("fn add") || hover.contains("i32"), "{hover}");

        let symbols = execute_navigation(
            &merge(base.clone(), json!({"operation": "document_symbols"})),
            &workspace,
            &cancellation,
            &StartGate::new(&unconfined(), None),
        )
        .await
        .unwrap();
        assert!(
            symbols.contains("add") && symbols.contains("main"),
            "{symbols}"
        );

        let workspace_symbols = execute_navigation(
            &merge(
                base.clone(),
                json!({"operation": "workspace_symbols", "query": "add"}),
            ),
            &workspace,
            &cancellation,
            &StartGate::new(&unconfined(), None),
        )
        .await
        .unwrap();
        assert!(workspace_symbols.contains("add"), "{workspace_symbols}");

        let diagnostics = execute_diagnostics(
            &json!({"path": "src/main.rs", "timeoutMs": 60000}),
            &workspace,
            &cancellation,
            &StartGate::new(&unconfined(), None),
        )
        .await
        .unwrap();
        assert!(
            diagnostics.contains("expected u32") || diagnostics.contains("mismatched types"),
            "{diagnostics}"
        );
    }

    #[tokio::test]
    #[ignore = "requires clangd on PATH"]
    async fn clangd_end_to_end() {
        let root = tempfile::tempdir().unwrap();
        let source = "int add(int a, int b) { return a + b; }\nint main() { const char* text = 1; return add(1, 2); }\n";
        fs::write(root.path().join("main.cc"), source).unwrap();
        let workspace = workspace(root.path());
        let cancellation = CancellationToken::new();
        let column = source.lines().nth(1).unwrap().find("add").unwrap() as u32 + 1;

        let diagnostics = execute_diagnostics(
            &json!({"path": "main.cc", "timeoutMs": 60000}),
            &workspace,
            &cancellation,
            &StartGate::new(&unconfined(), None),
        )
        .await
        .unwrap();
        assert!(
            diagnostics.contains("cannot initialize") || diagnostics.contains("const char"),
            "{diagnostics}"
        );

        let definition = execute_navigation(
            &json!({"operation": "definition", "path": "main.cc", "line": 2, "character": column, "timeoutMs": 60000}),
            &workspace,
            &cancellation,
        &StartGate::new(&unconfined(), None),
        )
        .await
        .unwrap();
        assert!(definition.contains("main.cc:1:"), "{definition}");
    }

    fn merge(mut base: Value, extra: Value) -> Value {
        let object = base.as_object_mut().unwrap();
        for (key, value) in extra.as_object().unwrap() {
            object.insert(key.clone(), value.clone());
        }
        base
    }

    #[cfg(unix)]
    #[test]
    fn read_text_for_positions_rejects_symlink_to_protected_path() {
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join(".env");
        fs::write(&secret, "SECRET=top-secret\n").unwrap();
        let alias = dir.path().join("public.rs");
        std::os::unix::fs::symlink(&secret, &alias).unwrap();
        assert!(
            read_text_for_positions(&alias).is_none(),
            "symlink to protected .env must not be read"
        );
    }

    #[test]
    fn render_diagnostics_and_locations_saturate_u32_max_positions() {
        let diag = Diagnostic {
            range: Range {
                start: crate::runtime::lsp::protocol::Position {
                    line: u32::MAX,
                    character: u32::MAX,
                },
                end: crate::runtime::lsp::protocol::Position {
                    line: u32::MAX,
                    character: u32::MAX,
                },
            },
            severity: Some(1),
            source: None,
            message: "overflow test".to_owned(),
        };
        let rendered = render_diagnostics(
            "a.rs",
            "",
            PositionEncoding::Utf16,
            &[diag],
            SeverityFilter::All,
        );
        assert!(
            rendered.contains(&format!("a.rs:{}:{}:", u32::MAX, u32::MAX)),
            "{rendered}"
        );
    }
}
