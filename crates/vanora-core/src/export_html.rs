//! Standalone HTML rendering for persisted Vanora sessions.
//!
//! The renderer is deliberately self-contained: session values are escaped
//! into static markup, images use validated inline raster data URLs, and the
//! page has no external scripts, stylesheets, or runtime dependencies.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::Value;
use vanora_session::{SessionEntry, SessionId, SessionSnapshot, SessionStore};

use crate::model::user_entry_content;

/// Export a saved session without starting an agent. The output file is
/// replaced only after rendering completes.
pub fn export_saved_session_html(
    store: &SessionStore,
    id: SessionId,
    working_directory: &Path,
    output_path: Option<&Path>,
) -> Result<PathBuf> {
    let snapshot = store
        .load(id)
        .with_context(|| format!("load session {id} for HTML export"))?;
    let path = resolve_session_export_path(working_directory, id, output_path)?;
    let store_dir = store
        .sessions_dir()
        .canonicalize()
        .context("resolve session store for HTML export")?;
    if path.starts_with(store_dir)
        && path.extension().is_some_and(|extension| {
            extension.eq_ignore_ascii_case("jsonl") || extension.eq_ignore_ascii_case("lock")
        })
    {
        anyhow::bail!(
            "HTML export would overwrite session storage at {}",
            path.display()
        );
    }

    let context = || format!("write HTML session export at {}", path.display());
    let directory = path
        .parent()
        .context("HTML export path has no parent directory")?;
    let mut file = tempfile::NamedTempFile::new_in(directory).with_context(context)?;
    write_html(&snapshot, file.as_file_mut()).with_context(context)?;
    file.persist(&path).with_context(context)?;
    Ok(path)
}

/// Export a complete session snapshot as a standalone HTML file.
///
/// The default filename is `vanora-session-{id}.html`. Relative paths are
/// resolved from `working_directory`. The destination's parent directory
/// must exist and an existing file at the destination will be overwritten.
pub(super) fn export_session_html(
    snapshot: &SessionSnapshot,
    working_directory: &Path,
    output_path: Option<&Path>,
) -> Result<PathBuf> {
    let path = resolve_session_export_path(working_directory, snapshot.id, output_path)?;
    let context = || format!("write HTML session export at {}", path.display());
    let mut file = File::create(&path).with_context(context)?;
    write_html(snapshot, &mut file).with_context(context)?;
    Ok(path)
}

fn write_html(snapshot: &SessionSnapshot, file: &mut File) -> io::Result<()> {
    let mut output = BufWriter::new(file);
    write_session_html(snapshot, &mut output)?;
    output.flush()
}

fn resolve_session_export_path(
    working_directory: &Path,
    session_id: SessionId,
    output_path: Option<&Path>,
) -> Result<PathBuf> {
    let mut path = match output_path.map(Path::as_os_str) {
        Some(path) if path.to_str().is_some_and(|path| path.trim().is_empty()) => {
            anyhow::bail!("HTML export output path cannot be empty")
        }
        Some(path) if path == "~" => {
            home_directory().context("cannot expand `~` because the home directory is unknown")?
        }
        Some(path) if path.as_encoded_bytes().starts_with(b"~/") => {
            let suffix = match path.to_str() {
                Some(path) => Path::new(&path[2..]),
                None => Path::new(path).strip_prefix("~")?,
            };
            home_directory()
                .context("cannot expand `~` because the home directory is unknown")?
                .join(suffix)
        }
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(format!("vanora-session-{session_id}.html")),
    };
    if !path.is_absolute() {
        path = working_directory.join(path);
    }

    let file_name = path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("HTML export path must name a file"))?;
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("HTML export path has no parent directory"))?;
    let parent = parent
        .canonicalize()
        .with_context(|| format!("resolve HTML export directory {}", parent.display()))?;
    Ok(parent.join(file_name))
}

fn home_directory() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// Write a complete session tree as a standalone HTML document.
///
/// Every persisted entry is included in append order. The sidebar links to
/// each entry and indents it under its parent; entries on the selected branch
/// and the active leaf are marked explicitly.
///
/// Sections are written incrementally. The caller owns output flushing.
pub fn write_session_html(snapshot: &SessionSnapshot, output: &mut impl Write) -> io::Result<()> {
    let active_path: HashSet<_> = snapshot
        .active_branch()
        .unwrap_or_default()
        .into_iter()
        .map(|entry| entry.id)
        .collect();
    let labels = snapshot.labels();
    let title = snapshot
        .display_name()
        .filter(|name| !name.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("Session {}", snapshot.id));

    let mut html = String::with_capacity(4096);
    html.push_str(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\n<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; img-src data:; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'\">\n<title>",
    );
    push_escaped(&mut html, &title);
    html.push_str(
        "</title>\n<style>
:root{color-scheme:light dark;font:15px/1.55 system-ui,-apple-system,BlinkMacSystemFont,\"Segoe UI\",sans-serif;background:#17191f;color:#e5e7eb}
*{box-sizing:border-box}body{margin:0}a{color:#7dd3fc;text-decoration:none}a:hover{text-decoration:underline}
#layout{display:grid;grid-template-columns:minmax(220px,300px) minmax(0,1fr);min-height:100vh}
aside{position:sticky;top:0;height:100vh;overflow:auto;padding:20px 14px;border-right:1px solid #353944;background:#1d2028}
aside h2{font-size:14px;text-transform:uppercase;letter-spacing:.08em;color:#aeb5c2;margin:0 0 14px}
aside ol{list-style:none;padding:0;margin:0}.nav-entry{margin:5px 0}.nav-entry a{display:block;padding:5px 8px;border-radius:6px;overflow-wrap:anywhere;color:#cbd5e1}
.nav-entry.active a{background:#263746;color:#bae6fd}.nav-entry.leaf a{box-shadow:inset 2px 0 #38bdf8}.nav-kind{font-size:11px;color:#9ca3af;text-transform:uppercase}
main{min-width:0;max-width:1100px;width:100%;margin:0 auto;padding:28px clamp(16px,4vw,56px)}
header{padding:18px 20px;margin-bottom:28px;border:1px solid #353944;border-radius:12px;background:#1d2028}
h1{font-size:24px;line-height:1.25;margin:0 0 10px;overflow-wrap:anywhere}header p{margin:4px 0;color:#aeb5c2;font-size:13px}
.entry{scroll-margin-top:18px;border:1px solid #353944;border-radius:12px;margin:14px 0;padding:16px 18px;background:#1d2028;min-width:0}
.entry.active{border-color:#38bdf8;box-shadow:0 0 0 1px #38bdf8}.entry-heading{display:flex;align-items:baseline;gap:10px;flex-wrap:wrap;margin-bottom:12px}
.entry-heading h2{font-size:14px;margin:0;text-transform:uppercase;letter-spacing:.06em}.entry-heading small,.meta{color:#9ca3af;font-size:12px}
.role-user h2{color:#86efac}.role-assistant h2{color:#93c5fd}.role-tool_result h2{color:#fcd34d}.role-system h2{color:#d8b4fe}
.content{overflow-wrap:anywhere}.content p{white-space:pre-wrap;margin:8px 0}.content pre{white-space:pre-wrap;overflow-wrap:anywhere;overflow:auto;max-height:60vh;margin:8px 0;padding:12px;border-radius:8px;background:#12141a;color:#d1d5db;font:13px/1.5 ui-monospace,SFMono-Regular,Consolas,monospace}
.block{margin:10px 0;padding:10px 12px;border-left:3px solid #4b5563;background:#191b22;border-radius:0 7px 7px 0}.block.thinking{border-color:#c084fc;color:#c4b5fd}.block.tool{border-color:#fbbf24}.block.error{border-color:#fb7185}
details{margin:8px 0}summary{cursor:pointer;color:#a5b4fc}.images{display:flex;flex-wrap:wrap;gap:10px;margin:10px 0}.images img{max-width:min(100%,480px);max-height:420px;object-fit:contain;border-radius:8px;border:1px solid #4b5563;background:#111}
.badge{display:inline-block;padding:2px 7px;border-radius:999px;background:#303541;color:#cbd5e1;font-size:11px}.badge.current{background:#075985;color:#e0f2fe}.badge.label{background:#365314;color:#ecfccb}
.empty{color:#9ca3af;font-style:italic}.metadata{margin-top:14px}
@media(max-width:760px){#layout{grid-template-columns:1fr}aside{position:relative;height:auto;max-height:32vh;border-right:0;border-bottom:1px solid #353944}main{padding:18px 12px}}
</style>\n</head>\n<body>\n<div id=\"layout\">\n<aside><h2>Session tree</h2><ol>",
    );
    output.write_all(html.as_bytes())?;
    html.clear();

    // Persisted parents precede their children, so each depth is available in
    // one pass. Only the capped display depth is needed for navigation.
    let mut depths = HashMap::<_, usize>::with_capacity(snapshot.entries.len());
    for entry in &snapshot.entries {
        let depth = entry
            .parent_id
            .and_then(|parent| depths.get(&parent))
            .map_or(0, |parent_depth| (parent_depth + 1).min(12));
        depths.insert(entry.id, depth);
        let id = entry.id.to_string();
        let active = active_path.contains(&entry.id);
        let is_leaf = snapshot.active_leaf == Some(entry.id);
        let preview = entry_preview(entry);
        let _ = write!(
            html,
            "<li class=\"nav-entry{}{}\" style=\"margin-left:{}px\"><a href=\"#entry-{}\"><span class=\"nav-kind\">",
            if active { " active" } else { "" },
            if is_leaf { " leaf" } else { "" },
            depth * 12,
            escape_attr(&id),
        );
        push_escaped(&mut html, &entry.kind);
        html.push_str("</span> ");
        push_escaped(&mut html, &preview);
        if let Some(label) = labels.get(&entry.id) {
            html.push_str(" <span class=\"badge label\">");
            push_escaped(&mut html, &label.label);
            html.push_str("</span>");
        }
        if is_leaf {
            html.push_str(" <span class=\"badge current\">active leaf</span>");
        }
        html.push_str("</a></li>");
        output.write_all(html.as_bytes())?;
        html.clear();
    }
    drop(depths);

    html.push_str("</ol></aside><main><header><h1>");
    push_escaped(&mut html, &title);
    html.push_str("</h1><p>Session ID: <code>");
    push_escaped(&mut html, &snapshot.id.to_string());
    let _ = write!(
        html,
        "</code></p><p>Created at (Unix ms): {}</p><p>Entries: {}</p>",
        snapshot.created_at_ms,
        snapshot.entries.len()
    );
    if let Some(active_leaf) = snapshot.active_leaf {
        html.push_str("<p>Active leaf: <code>");
        push_escaped(&mut html, &active_leaf.to_string());
        html.push_str("</code></p>");
    }
    html.push_str("</header>");

    if snapshot.entries.is_empty() {
        html.push_str("<p class=\"empty\">This session has no entries.</p>");
    }
    output.write_all(html.as_bytes())?;
    for entry in &snapshot.entries {
        html.clear();
        render_entry(
            &mut html,
            entry,
            active_path.contains(&entry.id),
            snapshot.active_leaf,
            labels.get(&entry.id),
        );
        output.write_all(html.as_bytes())?;
    }

    output.write_all(b"</main></div></body></html>\n")
}

fn entry_preview(entry: &SessionEntry) -> String {
    let data = &entry.data;
    if entry.kind == "label" {
        let label = data
            .get("label")
            .and_then(Value::as_str)
            .filter(|label| !label.is_empty())
            .unwrap_or("cleared");
        let target = data
            .get("targetId")
            .and_then(Value::as_str)
            .unwrap_or("unknown entry");
        return truncate_chars(&format!("{label} → {target}"), 90);
    }
    let payload = data.get("payload").unwrap_or(data);
    let preview = if let Some(user) = user_entry_content(data) {
        user.text.map(str::to_owned)
    } else {
        match data.get("type").and_then(Value::as_str) {
            Some("assistant") => payload
                .get("replay")
                .and_then(|replay| replay.get("content"))
                .and_then(Value::as_array)
                .and_then(|content| {
                    content
                        .iter()
                        .find(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                        .and_then(|block| block.get("text"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .or_else(|| {
                    payload
                        .get("text")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                }),
            Some("tool_result") => payload
                .get("replay")
                .and_then(|replay| replay.get("toolName"))
                .and_then(Value::as_str)
                .map(|name| format!("{name} result")),
            _ => None,
        }
    }
    .unwrap_or_else(|| compact_json(payload));
    truncate_chars(&preview, 90)
}

fn render_entry(
    html: &mut String,
    entry: &SessionEntry,
    is_on_active_branch: bool,
    active_leaf: Option<vanora_session::EntryId>,
    label: Option<&vanora_session::SessionEntryLabel>,
) {
    let id = entry.id.to_string();
    let is_active_leaf = active_leaf == Some(entry.id);
    let _ = write!(
        html,
        "<article class=\"entry{}\" id=\"entry-{}\"><div class=\"entry-heading\"><h2>",
        if is_active_leaf { " active" } else { "" },
        escape_attr(&id),
    );
    push_escaped(html, &entry.kind);
    html.push_str("</h2><small>");
    push_escaped(html, &id);
    let _ = write!(html, " · {} Unix ms</small>", entry.created_at_ms);
    if let Some(label) = label {
        html.push_str("<span class=\"badge label\">");
        push_escaped(html, &label.label);
        html.push_str("</span>");
    }
    if is_on_active_branch {
        html.push_str("<span class=\"badge\">active branch</span>");
    }
    if is_active_leaf {
        html.push_str("<span class=\"badge current\">active leaf</span>");
    }
    html.push_str("</div><div class=\"content\">");

    match entry.kind.as_str() {
        "message" => render_message(html, &entry.data),
        "goal_state" => render_json_details(html, "Goal state", &entry.data),
        "todo_state" => render_json_details(html, "Todo state", &entry.data),
        "context_edit" => render_json_details(html, "Context edit", &entry.data),
        "codemode_store" => render_json_details(html, "CodeMode store update", &entry.data),
        "thinking_level_change" => {
            let selection = entry
                .data
                .get("selection")
                .or_else(|| entry.data.get("level"))
                .unwrap_or(&entry.data);
            render_json_details(html, "Thinking selection", selection);
        }
        "model_change" => render_json_details(html, "Model selection", &entry.data),
        "agent_settings_change" => render_json_details(html, "Agent settings", &entry.data),
        "label" => render_label(html, &entry.data),
        _ => render_json_details(html, "Entry data", &entry.data),
    }

    html.push_str("</div></article>");
}

fn render_label(html: &mut String, data: &Value) {
    let target = data
        .get("targetId")
        .and_then(Value::as_str)
        .unwrap_or("unknown entry");
    let label = data
        .get("label")
        .and_then(Value::as_str)
        .filter(|label| !label.is_empty());
    html.push_str("<p><strong>Entry label:</strong> ");
    match label {
        Some(label) => {
            push_escaped(html, label);
            html.push_str(" for <a href=\"#entry-");
            push_escaped(html, target);
            html.push_str("\"><code>");
            push_escaped(html, target);
            html.push_str("</code></a></p>");
        }
        None => {
            html.push_str("cleared for <code>");
            push_escaped(html, target);
            html.push_str("</code></p>");
        }
    }
}

fn render_message(html: &mut String, data: &Value) {
    let message_type = data
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("message");
    let payload = data.get("payload").unwrap_or(data);
    let user = user_entry_content(data);
    let role = if user.is_some() {
        "user"
    } else {
        match message_type {
            "assistant" => "assistant",
            "tool_result" => "tool_result",
            _ => "system",
        }
    };
    let _ = write!(html, "<div class=\"role-{role}\">");

    if let Some(user) = user {
        if let Some(text) = user.text {
            render_text(html, text);
        }
        render_images(html, user.images);
    } else {
        match message_type {
            "assistant" => render_assistant(html, payload),
            "tool_result" => render_tool_result(html, payload),
            _ => render_json_details(html, "Message data", data),
        }
    }

    html.push_str("</div>");
}

fn render_assistant(html: &mut String, payload: &Value) {
    let replay = payload.get("replay");
    let content = replay
        .and_then(|replay| replay.get("content"))
        .and_then(Value::as_array);
    if let Some(content) = content {
        for block in content {
            render_assistant_block(html, block);
        }
    } else {
        if let Some(text) = payload.get("text").and_then(Value::as_str) {
            render_text(html, text);
        }
        if let Some(tool_calls) = payload.get("tool_calls").and_then(Value::as_array) {
            for call in tool_calls {
                render_tool_call(html, call);
            }
        }
    }

    let provider = replay
        .and_then(|replay| replay.get("provider"))
        .and_then(Value::as_str);
    let model = replay
        .and_then(|replay| replay.get("model"))
        .and_then(Value::as_str);
    let duration = replay
        .and_then(|replay| replay.get("durationMs"))
        .and_then(Value::as_u64);
    let stop_reason = replay
        .and_then(|replay| replay.get("stopReason"))
        .and_then(Value::as_str);
    let usage = replay
        .and_then(|replay| replay.get("usage"))
        .or_else(|| payload.get("usage"));
    if provider.is_some() || model.is_some() || duration.is_some() || stop_reason.is_some() {
        html.push_str("<p class=\"meta\">");
        if let Some(provider) = provider {
            push_escaped(html, provider);
        }
        if let Some(model) = model {
            if provider.is_some() {
                html.push_str(" / ");
            }
            push_escaped(html, model);
        }
        if let Some(duration) = duration {
            let _ = write!(html, " · {duration} ms");
        }
        if let Some(stop_reason) = stop_reason {
            html.push_str(" · ");
            push_escaped(html, stop_reason);
        }
        html.push_str("</p>");
    }
    if let Some(usage) = usage.filter(|usage| !usage.is_null()) {
        render_json_details(html, "Usage", usage);
    }
}

fn render_assistant_block(html: &mut String, block: &Value) {
    match block.get("type").and_then(Value::as_str) {
        Some("text") => {
            if let Some(text) = block.get("text").and_then(Value::as_str) {
                render_text(html, text);
            }
        }
        Some("thinking") => {
            let text = block
                .get("thinking")
                .and_then(Value::as_str)
                .unwrap_or_default();
            html.push_str("<details class=\"block thinking\"><summary>Thinking</summary><pre>");
            push_escaped(html, text);
            html.push_str("</pre></details>");
        }
        Some("toolCall") | Some("tool_call") => render_tool_call(html, block),
        _ => render_json_details(html, "Content block", block),
    }
}

fn render_tool_call(html: &mut String, call: &Value) {
    let name = call.get("name").and_then(Value::as_str).unwrap_or("tool");
    let id = call.get("id").and_then(Value::as_str).unwrap_or_default();
    let null = Value::Null;
    let arguments = call
        .get("arguments")
        .or_else(|| call.get("input"))
        .unwrap_or(&null);
    html.push_str("<details class=\"block tool\"><summary>Tool call: ");
    push_escaped(html, name);
    if !id.is_empty() {
        html.push_str(" <span class=\"meta\">(");
        push_escaped(html, id);
        html.push_str(")</span>");
    }
    html.push_str("</summary><pre>");
    push_escaped(html, &pretty_json(arguments));
    html.push_str("</pre>");
    if let Some(error) = call.get("argumentsError").and_then(Value::as_str) {
        html.push_str("<p class=\"meta\">Argument parse issue: ");
        push_escaped(html, error);
        html.push_str("</p>");
    }
    html.push_str("</details>");
}

fn render_tool_result(html: &mut String, payload: &Value) {
    let replay = payload.get("replay");
    let tool_name = replay
        .and_then(|message| message.get("toolName"))
        .and_then(Value::as_str);
    let is_error = replay
        .and_then(|message| message.get("isError"))
        .and_then(Value::as_bool)
        .or_else(|| payload.get("is_error").and_then(Value::as_bool))
        .unwrap_or(false);
    if is_error {
        html.push_str("<p class=\"badge\">Tool returned an error</p>");
    }
    if let Some(message) = replay {
        if let Some(content) = message.get("content").and_then(Value::as_array) {
            render_input_blocks(html, content);
        }
        let duration = message.get("durationMs").and_then(Value::as_u64);
        let call_id = message.get("toolCallId").and_then(Value::as_str);
        if let Some(value) = tool_name {
            html.push_str("<p class=\"meta\">Tool: ");
            push_escaped(html, value);
            if let Some(call_id) = call_id {
                html.push_str(" · Call ID: ");
                push_escaped(html, call_id);
            }
            if let Some(duration) = duration {
                let _ = write!(html, " · {duration} ms");
            }
            html.push_str("</p>");
        }
        if let Some(details) = message.get("details").filter(|details| !details.is_null()) {
            render_json_details(html, "Tool details", details);
        }
    } else if let Some(content) = payload.get("content").and_then(Value::as_str) {
        render_text(html, content);
    }
}

fn render_input_blocks(html: &mut String, blocks: &[Value]) {
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    render_text(html, text);
                }
            }
            Some("image") => render_images(html, std::slice::from_ref(block)),
            _ => render_json_details(html, "Tool output block", block),
        }
    }
}

fn render_images(html: &mut String, images: &[Value]) {
    if images.is_empty() {
        return;
    }
    html.push_str("<div class=\"images\">");
    for image in images {
        let data = image
            .get("data")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mime_type = image
            .get("mimeType")
            .or_else(|| image.get("mime_type"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        if is_safe_inline_raster(mime_type, data) {
            html.push_str("<img loading=\"lazy\" alt=\"Session image\" src=\"data:");
            push_escaped(html, mime_type);
            html.push_str(";base64,");
            push_escaped(html, data);
            html.push_str("\">");
        } else {
            html.push_str("<span class=\"badge\">Image omitted ");
            push_escaped(html, mime_type);
            html.push_str("</span>");
        }
    }
    html.push_str("</div>");
}

fn is_safe_inline_raster(mime_type: &str, data: &str) -> bool {
    matches!(
        mime_type.to_ascii_lowercase().as_str(),
        "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/avif"
    ) && !data.is_empty()
        && data
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'='))
}

fn render_text(html: &mut String, text: &str) {
    html.push_str("<p>");
    push_escaped(html, text);
    html.push_str("</p>");
}

fn render_json_details(html: &mut String, label: &str, value: &Value) {
    html.push_str("<details><summary>");
    push_escaped(html, label);
    html.push_str("</summary><pre>");
    push_escaped(html, &pretty_json(value));
    html.push_str("</pre></details>");
}

fn pretty_json(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

fn compact_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| value.to_string())
}

fn truncate_chars(value: &str, limit: usize) -> String {
    let mut chars = value.chars();
    let preview: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        format!("{preview}…")
    } else {
        preview
    }
}

fn push_escaped(html: &mut String, value: &str) {
    for character in value.chars() {
        match character {
            '&' => html.push_str("&amp;"),
            '<' => html.push_str("&lt;"),
            '>' => html.push_str("&gt;"),
            '"' => html.push_str("&quot;"),
            '\'' => html.push_str("&#39;"),
            _ => html.push(character),
        }
    }
}

fn escape_attr(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    push_escaped(&mut escaped, value);
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use vanora_session::{EntryId, SessionId, SessionMetadata};

    fn user_entry(parent_id: Option<EntryId>, text: &str) -> SessionEntry {
        SessionEntry {
            id: EntryId::new(),
            parent_id,
            created_at_ms: 0,
            kind: "message".to_owned(),
            data: json!({"type": "user", "payload": text}),
        }
    }

    #[cfg(unix)]
    #[test]
    fn exports_to_a_non_unicode_path() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        let directory = tempfile::tempdir().unwrap();
        let destination = Path::new(OsStr::from_bytes(b"history-\xff.html"));
        let snapshot = SessionSnapshot {
            id: SessionId::new(),
            created_at_ms: 0,
            metadata: SessionMetadata::empty(),
            entries: Vec::new(),
            active_leaf: None,
        };

        let path = export_session_html(&snapshot, directory.path(), Some(destination)).unwrap();

        assert_eq!(
            path,
            directory.path().canonicalize().unwrap().join(destination)
        );
        assert!(
            std::fs::read_to_string(path)
                .unwrap()
                .starts_with("<!doctype html>")
        );
    }

    #[test]
    fn renders_user_at_entries_in_navigation_and_content() {
        let entry = SessionEntry {
            id: EntryId::new(),
            parent_id: None,
            created_at_ms: 0,
            kind: "message".to_owned(),
            data: json!({
                "type": "user_at",
                "payload": {"text": "hello from user_at", "timestamp": 1}
            }),
        };
        let snapshot = SessionSnapshot {
            id: SessionId::new(),
            created_at_ms: 0,
            metadata: SessionMetadata::empty(),
            active_leaf: Some(entry.id),
            entries: vec![entry],
        };

        let mut output = Vec::new();
        write_session_html(&snapshot, &mut output).unwrap();
        let html = String::from_utf8(output).unwrap();

        assert!(html.contains("hello from user_at"));
        assert!(html.contains("<div class=\"role-user\"><p>hello from user_at</p></div>"));
    }

    #[test]
    fn renders_entry_labels_and_their_targets() {
        let root = user_entry(None, "label this message");
        let label = SessionEntry {
            id: EntryId::new(),
            parent_id: Some(root.id),
            created_at_ms: 0,
            kind: "label".to_owned(),
            data: json!({
                "targetId": root.id.to_string(),
                "label": "checkpoint <one>",
                "timestamp": 7
            }),
        };
        let snapshot = SessionSnapshot {
            id: SessionId::new(),
            created_at_ms: 0,
            metadata: SessionMetadata::empty(),
            entries: vec![root.clone(), label.clone()],
            active_leaf: Some(label.id),
        };

        let mut output = Vec::new();
        write_session_html(&snapshot, &mut output).unwrap();
        let html = String::from_utf8(output).unwrap();

        assert!(html.contains("checkpoint &lt;one&gt;"));
        assert!(html.contains("<span class=\"badge label\">checkpoint &lt;one&gt;</span>"));
        assert!(html.contains("<strong>Entry label:</strong> checkpoint &lt;one&gt; for"));
        assert!(html.contains(&format!("#entry-{}", root.id)));
        assert!(html.contains(" → "));
    }

    #[test]
    fn writes_capped_navigation_for_a_deep_forked_tree() {
        let mut entries = Vec::new();
        let mut parent = None;
        for _ in 0..16 {
            let entry = user_entry(parent, "main branch");
            parent = Some(entry.id);
            entries.push(entry);
        }
        let deep_entry = entries.last().unwrap().id;
        let fork = user_entry(Some(entries[1].id), "<fork>");
        let active_leaf = fork.id;
        entries.push(fork);
        let snapshot = SessionSnapshot {
            id: SessionId::new(),
            created_at_ms: 0,
            metadata: SessionMetadata::empty(),
            entries,
            active_leaf: Some(active_leaf),
        };

        let mut output = Vec::new();
        write_session_html(&snapshot, &mut output).unwrap();
        let html = String::from_utf8(output).unwrap();

        assert!(html.contains(&format!(
            "<li class=\"nav-entry\" style=\"margin-left:144px\"><a href=\"#entry-{deep_entry}\">"
        )));
        assert!(html.contains(&format!(
            "<li class=\"nav-entry active leaf\" style=\"margin-left:24px\"><a href=\"#entry-{active_leaf}\">"
        )));
        assert!(html.contains("<p>&lt;fork&gt;</p>"));
        assert!(html.ends_with("</body></html>\n"));
    }
}
