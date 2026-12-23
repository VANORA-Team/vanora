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

use crate::runtime::storage::transcript::{
    BRANCH_SUMMARY_ENTRY_KIND, COMPACTION_ENTRY_KIND, CompactionEntryData, SessionEntry, SessionId,
    SessionSnapshot, SessionStore,
};
use anyhow::{Context, Result};
use serde_json::Value;

use crate::runtime::model::user_entry_content;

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
    export_session_html(&snapshot, working_directory, output_path, Some(store))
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
    store: Option<&SessionStore>,
) -> Result<PathBuf> {
    let path = resolve_session_export_path(
        working_directory,
        snapshot.id,
        output_path,
        SessionExportFormat::Html,
    )?;
    if let Some(store) = store {
        check_export_destination(&path, store, "HTML")?;
    }
    let context = || format!("write HTML session export at {}", path.display());
    let directory = path
        .parent()
        .context("HTML export path has no parent directory")?;
    let mut file = tempfile::NamedTempFile::new_in(directory).with_context(context)?;
    write_html(snapshot, file.as_file_mut()).with_context(context)?;
    crate::file_replace::persist(file, &path).with_context(context)?;
    Ok(path)
}

/// The destination parent has already been canonicalized by the export path resolver.
pub fn check_export_destination(path: &Path, store: &SessionStore, format: &str) -> Result<()> {
    if !path.extension().is_some_and(|extension| {
        extension.eq_ignore_ascii_case("jsonl") || extension.eq_ignore_ascii_case("lock")
    }) {
        return Ok(());
    }
    match store.sessions_dir().canonicalize() {
        Ok(directory) if path.starts_with(&directory) => {
            anyhow::bail!(
                "{format} export would overwrite session storage at {}",
                path.display()
            );
        }
        Ok(_) => Ok(()),
        // A lazy session may not have created the store directory yet.
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("resolve session storage for export"),
    }
}

fn write_html(snapshot: &SessionSnapshot, file: &mut File) -> io::Result<()> {
    let mut output = BufWriter::new(file);
    write_session_html(snapshot, &mut output)?;
    output.flush()
}

/// A format supported by the session exporters.
#[derive(Clone, Copy)]
pub enum SessionExportFormat {
    Html,
    Jsonl,
}

impl SessionExportFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Html => "html",
            Self::Jsonl => "jsonl",
        }
    }
}

/// Resolve an explicit or default export destination on the filesystem receiving the file.
pub fn resolve_session_export_path(
    working_directory: &Path,
    session_id: SessionId,
    output_path: Option<&Path>,
    format: SessionExportFormat,
) -> Result<PathBuf> {
    let extension = format.extension();
    let format = extension.to_ascii_uppercase();
    let mut path = match output_path.map(Path::as_os_str) {
        Some(path) if path.to_str().is_some_and(|path| path.trim().is_empty()) => {
            anyhow::bail!("{format} export output path cannot be empty")
        }
        Some(path) if path == "~" => {
            home_directory().context("cannot expand `~` because the home directory is unknown")?
        }
        Some(path)
            if path.as_encoded_bytes().starts_with(b"~/")
                || (cfg!(windows) && path.as_encoded_bytes().starts_with(br"~\")) =>
        {
            let suffix = match path.to_str() {
                Some(path) => Path::new(&path[2..]),
                None => Path::new(path).strip_prefix("~")?,
            };
            home_directory()
                .context("cannot expand `~` because the home directory is unknown")?
                .join(suffix)
        }
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(format!("vanora-session-{session_id}.{extension}")),
    };
    if !path.is_absolute() {
        path = working_directory.join(path);
    }

    let file_name = path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("{format} export path must name a file"))?;
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("{format} export path has no parent directory"))?;
    let parent = parent
        .canonicalize()
        .with_context(|| format!("resolve {format} export directory {}", parent.display()))?;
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
:root{color-scheme:light dark;font:15px/1.55 system-ui,-apple-system,BlinkMacSystemFont,\"Segoe UI\",sans-serif;--bg:#17191f;--surface:#1d2028;--surface-subtle:#191b22;--code-bg:#12141a;--border:#353944;--border-strong:#4b5563;--quote-border:#64748b;--text:#e5e7eb;--text-muted:#aeb5c2;--text-subtle:#9ca3af;--text-secondary:#cbd5e1;--code-text:#d1d5db;--inline-code-text:#e2e8f0;--link:#7dd3fc;--nav-active-bg:#263746;--nav-active-text:#bae6fd;--accent:#38bdf8;--role-user:#86efac;--role-assistant:#93c5fd;--role-tool:#fcd34d;--role-system:#d8b4fe;--thinking-border:#c084fc;--thinking-text:#c4b5fd;--tool-border:#fbbf24;--error-border:#fb7185;--summary:#a5b4fc;--img-bg:#111;--badge-bg:#303541;--badge-text:#cbd5e1;--badge-current-bg:#075985;--badge-current-text:#e0f2fe;--badge-label-bg:#365314;--badge-label-text:#ecfccb;--tool-success:#86efac;--diff-add:#86efac;--diff-remove:#fca5a5;--diff-context:#9ca3af;--ansi-fg-black:#6b7280;--ansi-fg-red:#f87171;--ansi-fg-green:#4ade80;--ansi-fg-yellow:#facc15;--ansi-fg-blue:#60a5fa;--ansi-fg-magenta:#e879f9;--ansi-fg-cyan:#22d3ee;--ansi-fg-white:#f3f4f6;--ansi-fg-bright-black:#9ca3af;--ansi-fg-bright-red:#fca5a5;--ansi-fg-bright-green:#86efac;--ansi-fg-bright-yellow:#fde047;--ansi-fg-bright-blue:#93c5fd;--ansi-fg-bright-magenta:#f0abfc;--ansi-fg-bright-cyan:#67e8f9;--ansi-fg-bright-white:#ffffff;--ansi-bg-black:#111827;--ansi-bg-red:#7f1d1d;--ansi-bg-green:#14532d;--ansi-bg-yellow:#713f12;--ansi-bg-blue:#1e3a8a;--ansi-bg-magenta:#701a75;--ansi-bg-cyan:#164e63;--ansi-bg-white:#e5e7eb;--ansi-bg-white-fg:#111827;--ansi-bg-bright-black:#374151;--ansi-bg-bright-red:#991b1b;--ansi-bg-bright-green:#166534;--ansi-bg-bright-yellow:#854d0e;--ansi-bg-bright-blue:#1d4ed8;--ansi-bg-bright-magenta:#86198f;--ansi-bg-bright-cyan:#0e7490;--ansi-bg-bright-white:#f9fafb;--ansi-bg-bright-white-fg:#111827;background:var(--bg);color:var(--text)}
@media (prefers-color-scheme: light){:root{--bg:#f8fafc;--surface:#ffffff;--surface-subtle:#f1f5f9;--code-bg:#f1f5f9;--border:#cbd5e1;--border-strong:#94a3b8;--quote-border:#64748b;--text:#0f172a;--text-muted:#475569;--text-subtle:#64748b;--text-secondary:#334155;--code-text:#1e293b;--inline-code-text:#0f172a;--link:#0369a1;--nav-active-bg:#e0f2fe;--nav-active-text:#0c4a6e;--accent:#0284c7;--role-user:#15803d;--role-assistant:#1d4ed8;--role-tool:#b45309;--role-system:#7e22ce;--thinking-border:#9333ea;--thinking-text:#6b21a8;--tool-border:#d97706;--error-border:#e11d48;--summary:#4338ca;--img-bg:#f8fafc;--badge-bg:#e2e8f0;--badge-text:#334155;--badge-current-bg:#0284c7;--badge-current-text:#ffffff;--badge-label-bg:#dcfce7;--badge-label-text:#166534;--tool-success:#15803d;--diff-add:#15803d;--diff-remove:#b91c1c;--diff-context:#64748b;--ansi-fg-black:#1e293b;--ansi-fg-red:#b91c1c;--ansi-fg-green:#15803d;--ansi-fg-yellow:#a16207;--ansi-fg-blue:#1d4ed8;--ansi-fg-magenta:#a21caf;--ansi-fg-cyan:#0e7490;--ansi-fg-white:#475569;--ansi-fg-bright-black:#64748b;--ansi-fg-bright-red:#dc2626;--ansi-fg-bright-green:#16a34a;--ansi-fg-bright-yellow:#ca8a04;--ansi-fg-bright-blue:#2563eb;--ansi-fg-bright-magenta:#c026d3;--ansi-fg-bright-cyan:#0891b2;--ansi-fg-bright-white:#0f172a;--ansi-bg-black:#e2e8f0;--ansi-bg-red:#fee2e2;--ansi-bg-green:#dcfce7;--ansi-bg-yellow:#fef9c3;--ansi-bg-blue:#dbeafe;--ansi-bg-magenta:#fae8ff;--ansi-bg-cyan:#cffafe;--ansi-bg-white:#1e293b;--ansi-bg-white-fg:#f8fafc;--ansi-bg-bright-black:#cbd5e1;--ansi-bg-bright-red:#fecaca;--ansi-bg-bright-green:#bbf7d0;--ansi-bg-bright-yellow:#fef08a;--ansi-bg-bright-blue:#bfdbfe;--ansi-bg-bright-magenta:#f5d0fe;--ansi-bg-bright-cyan:#a5f3fc;--ansi-bg-bright-white:#0f172a;--ansi-bg-bright-white-fg:#f8fafc}}
*{box-sizing:border-box}body{margin:0}a{color:var(--link);text-decoration:none}a:hover{text-decoration:underline}
#layout{display:grid;grid-template-columns:minmax(220px,300px) minmax(0,1fr);min-height:100vh}
aside{position:sticky;top:0;height:100vh;overflow:auto;padding:20px 14px;border-right:1px solid var(--border);background:var(--surface)}
aside h2{font-size:14px;text-transform:uppercase;letter-spacing:.08em;color:var(--text-muted);margin:0 0 14px}
aside ol{list-style:none;padding:0;margin:0}.nav-entry{margin:5px 0}.nav-entry a{display:block;padding:5px 8px;border-radius:6px;overflow-wrap:anywhere;color:var(--text-secondary)}
.nav-entry.active a{background:var(--nav-active-bg);color:var(--nav-active-text)}.nav-entry.leaf a{box-shadow:inset 2px 0 var(--accent)}.nav-kind{font-size:11px;color:var(--text-subtle);text-transform:uppercase}
main{min-width:0;max-width:1100px;width:100%;margin:0 auto;padding:28px clamp(16px,4vw,56px)}
header{padding:18px 20px;margin-bottom:28px;border:1px solid var(--border);border-radius:12px;background:var(--surface)}
h1{font-size:24px;line-height:1.25;margin:0 0 10px;overflow-wrap:anywhere}header p{margin:4px 0;color:var(--text-muted);font-size:13px}
.entry{scroll-margin-top:18px;border:1px solid var(--border);border-radius:12px;margin:14px 0;padding:16px 18px;background:var(--surface);min-width:0}
.entry.active{border-color:var(--accent);box-shadow:0 0 0 1px var(--accent)}.entry-heading{display:flex;align-items:baseline;gap:10px;flex-wrap:wrap;margin-bottom:12px}
.entry-heading h2{font-size:14px;margin:0;text-transform:uppercase;letter-spacing:.06em}.entry-heading small,.meta{color:var(--text-subtle);font-size:12px}
.role-user h2{color:var(--role-user)}.role-assistant h2{color:var(--role-assistant)}.role-tool_result h2{color:var(--role-tool)}.role-system h2{color:var(--role-system)}
.content{overflow-wrap:anywhere}.content p{white-space:pre-wrap;margin:8px 0}.content pre{white-space:pre-wrap;overflow-wrap:anywhere;overflow:auto;max-height:60vh;margin:8px 0;padding:12px;border-radius:8px;background:var(--code-bg);color:var(--code-text);font:13px/1.5 ui-monospace,SFMono-Regular,Consolas,monospace}
.block{margin:10px 0;padding:10px 12px;border-left:3px solid var(--border-strong);background:var(--surface-subtle);border-radius:0 7px 7px 0}.block.thinking{border-color:var(--thinking-border);color:var(--thinking-text)}.block.tool{border-color:var(--tool-border)}.block.error{border-color:var(--error-border)}
details{margin:8px 0}summary{cursor:pointer;color:var(--summary)}.images{display:flex;flex-wrap:wrap;gap:10px;margin:10px 0}.images img{max-width:min(100%,480px);max-height:420px;object-fit:contain;border-radius:8px;border:1px solid var(--border-strong);background:var(--img-bg)}
.badge{display:inline-block;padding:2px 7px;border-radius:999px;background:var(--badge-bg);color:var(--badge-text);font-size:11px}.badge.current{background:var(--badge-current-bg);color:var(--badge-current-text)}.badge.label{background:var(--badge-label-bg);color:var(--badge-label-text)}.message-author{font-size:12px;font-weight:600;color:var(--role-user);margin:0 0 4px}
.empty{color:var(--text-subtle);font-style:italic}.metadata{margin-top:14px}
.content h1,.content h2,.content h3,.content h4,.content h5,.content h6{margin:16px 0 8px;line-height:1.3;color:var(--text)}
.content h1{font-size:22px}.content h2{font-size:19px}.content h3{font-size:17px}.content h4,.content h5,.content h6{font-size:15px}
.content blockquote{margin:10px 0;padding:8px 14px;border-left:3px solid var(--quote-border);background:var(--surface-subtle);color:var(--text-secondary);border-radius:0 7px 7px 0}
.content blockquote p{margin:4px 0}.content ul,.content ol{margin:8px 0;padding-left:26px}.content li{margin:3px 0}
.content code{font:13px/1.5 ui-monospace,SFMono-Regular,Consolas,monospace;background:var(--code-bg);padding:1px 4px;border-radius:4px;color:var(--inline-code-text)}
.content pre code{padding:0;background:none;border-radius:0}.content a{text-decoration:underline}
.content hr{border:0;border-top:1px solid var(--border-strong);margin:16px 0}
.content pre.tool-output,.content pre.diff{max-height:60vh}
.tool-success{color:var(--tool-success)!important}.tool-summary{color:var(--text-secondary)}
.diff-add{color:var(--diff-add)}.diff-remove{color:var(--diff-remove)}.diff-context{color:var(--diff-context)}
.ansi-bold{font-weight:600}.ansi-dim{opacity:.7}.ansi-italic{font-style:italic}.ansi-underline{text-decoration:underline}
.ansi-fg-black{color:var(--ansi-fg-black)}.ansi-fg-red{color:var(--ansi-fg-red)}.ansi-fg-green{color:var(--ansi-fg-green)}.ansi-fg-yellow{color:var(--ansi-fg-yellow)}.ansi-fg-blue{color:var(--ansi-fg-blue)}.ansi-fg-magenta{color:var(--ansi-fg-magenta)}.ansi-fg-cyan{color:var(--ansi-fg-cyan)}.ansi-fg-white{color:var(--ansi-fg-white)}
.ansi-fg-bright-black{color:var(--ansi-fg-bright-black)}.ansi-fg-bright-red{color:var(--ansi-fg-bright-red)}.ansi-fg-bright-green{color:var(--ansi-fg-bright-green)}.ansi-fg-bright-yellow{color:var(--ansi-fg-bright-yellow)}.ansi-fg-bright-blue{color:var(--ansi-fg-bright-blue)}.ansi-fg-bright-magenta{color:var(--ansi-fg-bright-magenta)}.ansi-fg-bright-cyan{color:var(--ansi-fg-bright-cyan)}.ansi-fg-bright-white{color:var(--ansi-fg-bright-white)}
.ansi-bg-black{background-color:var(--ansi-bg-black)}.ansi-bg-red{background-color:var(--ansi-bg-red)}.ansi-bg-green{background-color:var(--ansi-bg-green)}.ansi-bg-yellow{background-color:var(--ansi-bg-yellow)}.ansi-bg-blue{background-color:var(--ansi-bg-blue)}.ansi-bg-magenta{background-color:var(--ansi-bg-magenta)}.ansi-bg-cyan{background-color:var(--ansi-bg-cyan)}.ansi-bg-white{background-color:var(--ansi-bg-white);color:var(--ansi-bg-white-fg)}
.ansi-bg-bright-black{background-color:var(--ansi-bg-bright-black)}.ansi-bg-bright-red{background-color:var(--ansi-bg-bright-red)}.ansi-bg-bright-green{background-color:var(--ansi-bg-bright-green)}.ansi-bg-bright-yellow{background-color:var(--ansi-bg-bright-yellow)}.ansi-bg-bright-blue{background-color:var(--ansi-bg-bright-blue)}.ansi-bg-bright-magenta{background-color:var(--ansi-bg-bright-magenta)}.ansi-bg-bright-cyan{background-color:var(--ansi-bg-bright-cyan)}.ansi-bg-bright-white{background-color:var(--ansi-bg-bright-white);color:var(--ansi-bg-bright-white-fg)}
@media(max-width:760px){#layout{grid-template-columns:1fr}aside{position:relative;height:auto;max-height:32vh;border-right:0;border-bottom:1px solid var(--border)}main{padding:18px 12px}}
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
    // The export covers the whole tree, including model calls outside assistant replies.
    let stats = crate::runtime::session_read::compute_session_stats(snapshot, Some(snapshot.id));
    let tokens = &stats.tokens;
    if tokens.total > 0 {
        let _ = write!(
            html,
            "<p>{} tokens · {} input · {} output</p>",
            tokens.total, tokens.input, tokens.output
        );
        // A provider that does not count the cache leaves it unreported, which is not a cache
        // that missed, so the export names which of the two the session recorded.
        for (what, count) in [
            (
                "cache read",
                stats.cache_read_known().then_some(tokens.cache_read),
            ),
            (
                "cache write",
                stats.cache_write_known().then_some(tokens.cache_write),
            ),
        ] {
            html.push_str("<p>");
            match count {
                Some(count) => {
                    let _ = write!(html, "{count} ");
                }
                None => html.push_str("unreported "),
            }
            push_escaped(&mut html, what);
            html.push_str("</p>");
        }
    }
    if stats.cost.is_finite() && stats.cost > 0.0 {
        let _ = write!(html, "<p>Cost: ${:.3}</p>", stats.cost);
    }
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

fn normalize_preview(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn entry_preview(entry: &SessionEntry) -> String {
    let data = &entry.data;
    if entry.kind == COMPACTION_ENTRY_KIND {
        let summary = data
            .get("summary")
            .and_then(Value::as_str)
            .map(normalize_preview)
            .filter(|summary| !summary.is_empty())
            .unwrap_or_else(|| "compaction summary".to_owned());
        return truncate_chars(&summary, 90);
    }
    if entry.kind == BRANCH_SUMMARY_ENTRY_KIND {
        let summary = data
            .get("summary")
            .and_then(Value::as_str)
            .map(normalize_preview)
            .unwrap_or_else(|| "branch summary".to_owned());
        return truncate_chars(&summary, 90);
    }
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
    active_leaf: Option<crate::runtime::storage::transcript::EntryId>,
    label: Option<&crate::runtime::storage::transcript::SessionEntryLabel>,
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
        "custom_message"
            if entry.data["customType"] == crate::runtime::RUNTIME_NOTIFICATION_TYPE =>
        {
            if let Some(text) = entry.data["content"].as_str() {
                render_text(html, text);
            }
        }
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
        "branch_summary" => render_branch_summary(html, entry),
        COMPACTION_ENTRY_KIND => render_compaction(html, entry),
        _ => render_json_details(html, "Entry data", &entry.data),
    }

    html.push_str("</div></article>");
}

fn render_branch_summary(html: &mut String, entry: &SessionEntry) {
    let from_id = entry
        .data
        .get("fromId")
        .and_then(Value::as_str)
        .unwrap_or("root");
    html.push_str("<p><strong>Branch summary</strong> from ");
    render_entry_link_or_root(html, from_id);
    html.push_str(" to ");
    match entry.parent_id {
        Some(target) => {
            let target = target.to_string();
            render_entry_link_or_root(html, &target);
        }
        None => html.push_str("<code>root</code>"),
    }
    html.push_str("</p>");
    if let Some(summary) = entry.data.get("summary").and_then(Value::as_str) {
        render_text(html, summary);
    }
    if let Some(details) = entry
        .data
        .get("details")
        .filter(|details| !details.is_null())
    {
        render_json_details(html, "Branch summary details", details);
    }
}

fn render_compaction(html: &mut String, entry: &SessionEntry) {
    let data = CompactionEntryData::from_entry(entry).unwrap_or_else(|| CompactionEntryData {
        summary: entry
            .data
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        first_kept_entry_id: entry
            .data
            .get("firstKeptEntryId")
            .and_then(Value::as_str)
            .map(str::to_owned),
        tokens_before: entry
            .data
            .get("tokensBefore")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        details: entry.data.get("details").cloned(),
        from_hook: false,
        usage: entry.data.get("usage").cloned(),
    });
    html.push_str("<p><strong>Compaction summary</strong>");
    if data.tokens_before > 0 {
        let _ = write!(
            html,
            " · estimated context before compaction: {} tokens",
            data.tokens_before
        );
    }
    html.push_str("</p>");
    if let Some(first_kept_entry_id) = data.first_kept_entry_id.as_deref() {
        html.push_str("<p>First kept entry: ");
        render_entry_link_or_root(html, first_kept_entry_id);
        html.push_str("</p>");
    }
    if data.summary.trim().is_empty() {
        html.push_str("<p class=\"empty\">Provider-native compaction with no text summary.</p>");
    } else {
        render_text(html, &data.summary);
    }
    if let Some(details) = data.details.filter(|details| !details.is_null()) {
        render_json_details(html, "Compaction details", &details);
    }
}

fn render_entry_link_or_root(html: &mut String, entry_id: &str) {
    if entry_id == "root" {
        html.push_str("<code>root</code>");
        return;
    }
    html.push_str("<a href=\"#entry-");
    push_escaped(html, entry_id);
    html.push_str("\"><code>");
    push_escaped(html, entry_id);
    html.push_str("</code></a>");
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
        if let Some(author) = user.author {
            html.push_str("<div class=\"message-author\">");
            push_escaped(html, &author.name);
            if user.room_class == Some(crate::protocol::RoomMessageClass::Chitchat) {
                html.push_str(" <span class=\"badge\">chat</span>");
            }
            html.push_str("</div>");
        }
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
            push_ansi_text(html, text);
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
        let details = message.get("details");
        if let Some(content) = message.get("content").and_then(Value::as_array) {
            let text = content
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n");
            if !text.is_empty() {
                render_tool_result_text(html, tool_name, &text, details);
            }
            for block in content {
                if block.get("type").and_then(Value::as_str) != Some("text") {
                    render_input_blocks(html, std::slice::from_ref(block));
                }
            }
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
        if let Some(details) = details.filter(|details| !details.is_null()) {
            let has_edit_diff = (tool_name == Some("edit") && details.get("editDiff").is_some())
                || (tool_name == Some("apply_patch") && details.get("files").is_some());
            if !has_edit_diff {
                render_json_details(html, "Tool details", details);
            }
        }
    } else if let Some(content) = payload.get("content").and_then(Value::as_str) {
        render_tool_result_text(html, tool_name, content, None);
    }
}

fn render_tool_result_text(
    html: &mut String,
    tool_name: Option<&str>,
    text: &str,
    details: Option<&Value>,
) {
    match tool_name.unwrap_or_default() {
        "edit" => render_edit_result(html, text, details),
        "apply_patch" => render_patch_result(html, text, details),
        "bash" | "write_stdin" | "process" => {
            render_preformatted_tool_output(html, text, "shell-output")
        }
        "read" => render_preformatted_tool_output(html, text, "read-output"),
        "write" => {
            if !text.is_empty() {
                html.push_str("<p class=\"tool-success\">");
                push_ansi_text(html, text);
                html.push_str("</p>");
            }
        }
        _ => render_preformatted_tool_output(html, text, "tool-output"),
    }
}

fn render_preformatted_tool_output(html: &mut String, text: &str, class: &str) {
    if text.is_empty() {
        return;
    }
    html.push_str("<pre class=\"tool-output ");
    html.push_str(class);
    html.push_str("\">");
    push_ansi_text(html, text);
    html.push_str("</pre>");
}

fn render_edit_result(html: &mut String, text: &str, details: Option<&Value>) {
    let Some(edit_diff) = details.and_then(|details| details.get("editDiff")) else {
        render_preformatted_tool_output(html, text, "edit-output");
        return;
    };
    let path = edit_diff
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("unknown path");
    let replacements = edit_diff
        .get("replacementCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let added = edit_diff
        .get("addedLines")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let removed = edit_diff
        .get("removedLines")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    html.push_str("<p class=\"meta tool-summary\">Edit <code>");
    push_escaped(html, path);
    let _ = write!(
        html,
        "</code> · {replacements} replacement(s) · <span class=\"diff-add\">+{added}</span>/<span class=\"diff-remove\">-{removed}</span> lines</p>"
    );
    if let Some(diff) = details
        .and_then(|details| details.get("diff"))
        .or_else(|| edit_diff.get("diff"))
        .and_then(Value::as_str)
    {
        render_diff_block(html, diff);
    }
    if !text.is_empty() {
        html.push_str("<p class=\"tool-success\">");
        push_ansi_text(html, text);
        html.push_str("</p>");
    }
}

/// One unified-diff block, with the added, removed, and context rows classed.
fn render_diff_block(html: &mut String, diff: &str) {
    html.push_str("<pre class=\"diff\">");
    for (index, line) in diff.lines().enumerate() {
        if index > 0 {
            html.push('\n');
        }
        let class = match line.as_bytes().first() {
            Some(b'+') => Some("diff-add"),
            Some(b'-') => Some("diff-remove"),
            Some(b' ') => Some("diff-context"),
            _ => None,
        };
        if let Some(class) = class {
            html.push_str("<span class=\"");
            html.push_str(class);
            html.push_str("\">");
        }
        push_ansi_text(html, line);
        if class.is_some() {
            html.push_str("</span>");
        }
    }
    html.push_str("</pre>");
}

/// The rows of an `apply_patch` result: one summary, then each file's diff.
fn render_patch_result(html: &mut String, text: &str, details: Option<&Value>) {
    let Some(files) = details
        .and_then(|details| details.get("files"))
        .and_then(Value::as_array)
    else {
        render_preformatted_tool_output(html, text, "tool-output");
        return;
    };
    let sum = |field: &str| -> u64 {
        files
            .iter()
            .filter_map(|file| file.get(field).and_then(Value::as_u64))
            .sum()
    };
    html.push_str("<p class=\"meta tool-summary\">Patch · ");
    let _ = write!(
        html,
        "{} file(s) · <span class=\"diff-add\">+{}</span>/<span class=\"diff-remove\">-{}</span> lines</p>",
        files.len(),
        sum("addedLines"),
        sum("removedLines")
    );
    for file in files {
        let marker = match file.get("action").and_then(Value::as_str) {
            Some("added") => "A",
            Some("deleted") => "D",
            _ => "M",
        };
        html.push_str("<p class=\"meta\">");
        html.push_str(marker);
        html.push_str(" <code>");
        push_escaped(
            html,
            file.get("path")
                .and_then(Value::as_str)
                .unwrap_or("unknown path"),
        );
        html.push_str("</code>");
        if let Some(target) = file.get("movedTo").and_then(Value::as_str) {
            html.push_str(" → <code>");
            push_escaped(html, target);
            html.push_str("</code>");
        }
        html.push_str("</p>");
        if let Some(diff) = file.get("diff").and_then(Value::as_str) {
            render_diff_block(html, diff);
        }
    }
    if !text.is_empty() {
        html.push_str("<p class=\"tool-success\">");
        push_ansi_text(html, text);
        html.push_str("</p>");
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
    if text.is_empty() {
        html.push_str("<p></p>");
        return;
    }
    render_markdown(html, text);
}

/// Deepest nesting of quotes that is shown as such. Every level is one more
/// recursion, so a message of nothing but `>` could otherwise use up the stack.
const MAX_QUOTE_DEPTH: usize = 100;

fn render_markdown(html: &mut String, text: &str) {
    let lines: Vec<&str> = text.lines().collect();
    render_markdown_lines(html, &lines, 0);
}

fn render_markdown_lines(html: &mut String, lines: &[&str], quote_depth: usize) {
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        if line.trim().is_empty() {
            index += 1;
            continue;
        }
        if let Some(fence) = MarkdownFence::start(line) {
            index += 1;
            let mut code_lines = Vec::new();
            while index < lines.len() && !fence.closes(lines[index]) {
                code_lines.push(lines[index]);
                index += 1;
            }
            if index < lines.len() {
                index += 1;
            }
            html.push_str("<pre class=\"code\"><code");
            if let Some(language) = fence.language.as_deref() {
                html.push_str(" class=\"language-");
                push_escaped(html, language);
                html.push('"');
            }
            html.push('>');
            for (line_index, code_line) in code_lines.iter().enumerate() {
                if line_index > 0 {
                    html.push('\n');
                }
                push_ansi_text(html, code_line);
            }
            html.push_str("</code></pre>");
            continue;
        }
        if let Some((level, heading)) = markdown_heading(line) {
            let _ = write!(html, "<h{level}>");
            render_markdown_inline(html, heading);
            let _ = write!(html, "</h{level}>");
            index += 1;
            continue;
        }
        if is_thematic_break(line) {
            html.push_str("<hr>");
            index += 1;
            continue;
        }
        if quote_depth < MAX_QUOTE_DEPTH && strip_blockquote(line).is_some() {
            let mut quote_lines = Vec::new();
            while index < lines.len() {
                let Some(quote_line) = strip_blockquote(lines[index]) else {
                    break;
                };
                quote_lines.push(quote_line);
                index += 1;
            }
            html.push_str("<blockquote>");
            render_markdown_lines(html, &quote_lines, quote_depth + 1);
            html.push_str("</blockquote>");
            continue;
        }
        if let Some((ordered, _content_start)) = markdown_list_item(line) {
            html.push_str(if ordered { "<ol>" } else { "<ul>" });
            while index < lines.len() {
                let Some((item_ordered, item_content_start)) = markdown_list_item(lines[index])
                else {
                    break;
                };
                if item_ordered != ordered {
                    break;
                }
                html.push_str("<li>");
                render_markdown_inline(html, &lines[index][item_content_start..]);
                index += 1;
                while index < lines.len() && !lines[index].trim().is_empty() {
                    if markdown_list_item(lines[index]).is_some()
                        || is_markdown_block_start(lines[index])
                    {
                        break;
                    }
                    if !lines[index].starts_with(' ') && !lines[index].starts_with('\t') {
                        break;
                    }
                    html.push(' ');
                    render_markdown_inline(html, lines[index].trim());
                    index += 1;
                }
                html.push_str("</li>");
                while index < lines.len() && lines[index].trim().is_empty() {
                    index += 1;
                }
                if index >= lines.len() {
                    break;
                }
                if let Some((next_ordered, _)) = markdown_list_item(lines[index])
                    && next_ordered == ordered
                {
                    continue;
                }
                break;
            }
            html.push_str(if ordered { "</ol>" } else { "</ul>" });
            continue;
        }

        let mut paragraph = Vec::new();
        while index < lines.len() {
            let paragraph_line = lines[index];
            if paragraph_line.trim().is_empty() {
                break;
            }
            if !paragraph.is_empty() && is_markdown_block_start(paragraph_line) {
                break;
            }
            paragraph.push(paragraph_line);
            index += 1;
        }
        html.push_str("<p>");
        for (line_index, paragraph_line) in paragraph.iter().enumerate() {
            if line_index > 0 {
                html.push('\n');
            }
            render_markdown_inline(html, paragraph_line);
        }
        html.push_str("</p>");
    }
}

struct MarkdownFence {
    marker: u8,
    length: usize,
    language: Option<String>,
}

impl MarkdownFence {
    fn start(line: &str) -> Option<Self> {
        let trimmed = line.trim_start();
        let marker = *trimmed.as_bytes().first()?;
        if !matches!(marker, b'`' | b'~') {
            return None;
        }
        let length = trimmed
            .as_bytes()
            .iter()
            .take_while(|byte| **byte == marker)
            .count();
        if length < 3 {
            return None;
        }
        let info = trimmed[length..].trim();
        if marker == b'`' && info.contains('`') {
            return None;
        }
        Some(Self {
            marker,
            length,
            language: info
                .split_whitespace()
                .next()
                .filter(|language| !language.is_empty())
                .map(str::to_owned),
        })
    }

    fn closes(&self, line: &str) -> bool {
        let trimmed = line.trim();
        let run = trimmed
            .as_bytes()
            .iter()
            .take_while(|byte| **byte == self.marker)
            .count();
        run >= self.length
            && trimmed.as_bytes()[run..]
                .iter()
                .all(u8::is_ascii_whitespace)
    }
}

fn markdown_heading(line: &str) -> Option<(usize, &str)> {
    let trimmed = line.trim_start();
    let level = trimmed.bytes().take_while(|byte| *byte == b'#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let rest = &trimmed[level..];
    if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
        return None;
    }
    Some((level, rest.trim()))
}

fn strip_blockquote(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    trimmed
        .strip_prefix('>')
        .map(|rest| rest.strip_prefix(' ').unwrap_or(rest))
}

fn markdown_list_item(line: &str) -> Option<(bool, usize)> {
    let trimmed = line.trim_start();
    let indent = line.len().saturating_sub(trimmed.len());
    if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ ") {
        return Some((false, indent + 2));
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let rest = &trimmed[digits..];
    if rest.starts_with(". ") || rest.starts_with(") ") {
        return Some((true, indent + digits + 2));
    }
    None
}

fn is_thematic_break(line: &str) -> bool {
    let compact = line
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect::<String>();
    let Some(marker) = compact.chars().next() else {
        return false;
    };
    matches!(marker, '-' | '*' | '_')
        && compact.chars().count() >= 3
        && compact.chars().all(|character| character == marker)
}

fn is_markdown_block_start(line: &str) -> bool {
    MarkdownFence::start(line).is_some()
        || markdown_heading(line).is_some()
        || is_thematic_break(line)
        || strip_blockquote(line).is_some()
        || markdown_list_item(line).is_some()
}

fn render_markdown_inline(html: &mut String, text: &str) {
    let mut index = 0;
    let mut literal_start = 0;
    while index < text.len() {
        let rest = &text[index..];
        if let Some(escaped) = rest.strip_prefix('\\')
            && let Some(character) = escaped.chars().next()
            && character.is_ascii_punctuation()
        {
            push_ansi_text(html, &text[literal_start..index]);
            push_escaped(html, &character.to_string());
            index += 1 + character.len_utf8();
            literal_start = index;
            continue;
        }
        if rest.starts_with('`') {
            let ticks = rest.bytes().take_while(|byte| *byte == b'`').count();
            let marker = "`".repeat(ticks);
            if let Some(close_offset) = text[index + ticks..].find(&marker) {
                let close = index + ticks + close_offset;
                if close > index + ticks {
                    push_ansi_text(html, &text[literal_start..index]);
                    html.push_str("<code>");
                    push_ansi_text(html, &text[index + ticks..close]);
                    html.push_str("</code>");
                    index = close + ticks;
                    literal_start = index;
                    continue;
                }
            }
        }
        let mut formatted = false;
        for (marker, open, close) in [
            ("**", "<strong>", "</strong>"),
            ("__", "<strong>", "</strong>"),
            ("*", "<em>", "</em>"),
            ("_", "<em>", "</em>"),
        ] {
            if !rest.starts_with(marker) {
                continue;
            }
            if let Some(close_offset) = text[index + marker.len()..].find(marker) {
                let end = index + marker.len() + close_offset;
                if end > index + marker.len() {
                    push_ansi_text(html, &text[literal_start..index]);
                    html.push_str(open);
                    render_markdown_inline(html, &text[index + marker.len()..end]);
                    html.push_str(close);
                    index = end + marker.len();
                    literal_start = index;
                    formatted = true;
                    break;
                }
            }
        }
        if formatted {
            continue;
        }
        if rest.starts_with('[')
            && let Some(label_end_offset) = rest[1..].find(']')
        {
            let label_end = index + 1 + label_end_offset;
            let url_start = label_end + 1;
            if text[url_start..].starts_with('(')
                && let Some(url_end_offset) = text[url_start + 1..].find(')')
            {
                let url_end = url_start + 1 + url_end_offset;
                let label = &text[index + 1..label_end];
                let url = text[url_start + 1..url_end].trim();
                push_ansi_text(html, &text[literal_start..index]);
                if is_safe_markdown_url(url) {
                    html.push_str("<a href=\"");
                    push_escaped(html, url);
                    html.push_str("\" rel=\"noopener noreferrer\">");
                    render_markdown_inline(html, label);
                    html.push_str("</a>");
                } else {
                    render_markdown_inline(html, label);
                    html.push_str(" <span class=\"meta\">(");
                    push_escaped(html, url);
                    html.push_str(")</span>");
                }
                index = url_end + 1;
                literal_start = index;
                continue;
            }
        }
        let character = rest.chars().next().expect("non-empty remainder");
        index += character.len_utf8();
    }
    push_ansi_text(html, &text[literal_start..]);
}

fn is_safe_markdown_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || lower.starts_with('/')
        || lower.starts_with('#')
        || lower.starts_with("./")
        || lower.starts_with("../")
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct AnsiStyle {
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    foreground: Option<AnsiColor>,
    background: Option<AnsiColor>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AnsiColor {
    Basic(u8),
    Indexed(u8),
    Rgb(u8, u8, u8),
}

const ANSI_COLOR_NAMES: [&str; 16] = [
    "black",
    "red",
    "green",
    "yellow",
    "blue",
    "magenta",
    "cyan",
    "white",
    "bright-black",
    "bright-red",
    "bright-green",
    "bright-yellow",
    "bright-blue",
    "bright-magenta",
    "bright-cyan",
    "bright-white",
];

fn push_ansi_text(html: &mut String, text: &str) {
    let bytes = text.as_bytes();
    let mut style = AnsiStyle::default();
    let mut run_start = 0;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            0x1b => {
                push_styled_text(html, &text[run_start..index], style);
                // Only SGR changes the exported style; every other sequence is zero-width.
                match crate::ansi::sequence_len(&text[index..]) {
                    Some(len) => {
                        let sequence = &text[index..index + len];
                        if let Some(parameters) = sequence
                            .strip_prefix("\x1b[")
                            .and_then(|body| body.strip_suffix('m'))
                        {
                            apply_sgr(parameters, &mut style);
                        }
                        index += len;
                    }
                    // An unterminated sequence carries no text of its own: drop what is left.
                    None => index += crate::ansi::unterminated_len(&text[index..]),
                }
                run_start = index;
            }
            0x0a | 0x09 => index += 1,
            0x00..=0x08 | 0x0b | 0x0c | 0x0d | 0x0e..=0x1f | 0x7f => {
                push_styled_text(html, &text[run_start..index], style);
                index += 1;
                run_start = index;
            }
            _ => index += 1,
        }
    }
    push_styled_text(html, &text[run_start..], style);
}

fn push_styled_text(html: &mut String, text: &str, style: AnsiStyle) {
    if text.is_empty() {
        return;
    }
    let mut classes = Vec::new();
    if style.bold {
        classes.push("ansi-bold".to_owned());
    }
    if style.dim {
        classes.push("ansi-dim".to_owned());
    }
    if style.italic {
        classes.push("ansi-italic".to_owned());
    }
    if style.underline {
        classes.push("ansi-underline".to_owned());
    }
    if let Some(color) = style.foreground
        && let AnsiColor::Basic(index) = color
    {
        classes.push(format!("ansi-fg-{}", ANSI_COLOR_NAMES[index as usize]));
    }
    if let Some(color) = style.background
        && let AnsiColor::Basic(index) = color
    {
        classes.push(format!("ansi-bg-{}", ANSI_COLOR_NAMES[index as usize]));
    }
    let mut declarations = Vec::new();
    if let Some((red, green, blue)) = style.foreground.and_then(ansi_rgb) {
        declarations.push(format!("color:#{red:02x}{green:02x}{blue:02x}"));
    }
    if let Some((red, green, blue)) = style.background.and_then(ansi_rgb) {
        declarations.push(format!("background-color:#{red:02x}{green:02x}{blue:02x}"));
    }
    if classes.is_empty() && declarations.is_empty() {
        push_escaped(html, text);
        return;
    }
    html.push_str("<span");
    if !classes.is_empty() {
        html.push_str(" class=\"");
        html.push_str(&classes.join(" "));
        html.push('"');
    }
    if !declarations.is_empty() {
        html.push_str(" style=\"");
        html.push_str(&declarations.join(";"));
        html.push('"');
    }
    html.push('>');
    push_escaped(html, text);
    html.push_str("</span>");
}

fn apply_sgr(parameters: &str, style: &mut AnsiStyle) {
    let values = parameters
        .split(';')
        .map(|value| value.parse::<u16>().unwrap_or(0))
        .collect::<Vec<_>>();
    let mut index = 0;
    while index < values.len() {
        match values[index] {
            0 => *style = AnsiStyle::default(),
            1 => style.bold = true,
            2 => style.dim = true,
            3 => style.italic = true,
            4 => style.underline = true,
            22 => {
                style.bold = false;
                style.dim = false;
            }
            23 => style.italic = false,
            24 => style.underline = false,
            30..=37 => style.foreground = Some(AnsiColor::Basic((values[index] - 30) as u8)),
            39 => style.foreground = None,
            40..=47 => style.background = Some(AnsiColor::Basic((values[index] - 40) as u8)),
            49 => style.background = None,
            90..=97 => style.foreground = Some(AnsiColor::Basic((values[index] - 90 + 8) as u8)),
            100..=107 => {
                style.background = Some(AnsiColor::Basic((values[index] - 100 + 8) as u8));
            }
            38 | 48 => {
                let target = if values[index] == 38 {
                    &mut style.foreground
                } else {
                    &mut style.background
                };
                match values.get(index + 1).copied() {
                    Some(5) => {
                        if let Some(value) = values.get(index + 2).copied() {
                            *target = Some(AnsiColor::from_indexed(value.min(255) as u8));
                            index += 2;
                        }
                    }
                    Some(2) => {
                        if let (Some(red), Some(green), Some(blue)) = (
                            values.get(index + 2).copied(),
                            values.get(index + 3).copied(),
                            values.get(index + 4).copied(),
                        ) {
                            *target = Some(AnsiColor::Rgb(
                                red.min(255) as u8,
                                green.min(255) as u8,
                                blue.min(255) as u8,
                            ));
                            index += 4;
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        index += 1;
    }
}

impl AnsiColor {
    fn from_indexed(index: u8) -> Self {
        if index < 16 {
            Self::Basic(index)
        } else {
            Self::Indexed(index)
        }
    }
}

fn ansi_rgb(color: AnsiColor) -> Option<(u8, u8, u8)> {
    match color {
        AnsiColor::Basic(_) => None,
        AnsiColor::Rgb(red, green, blue) => Some((red, green, blue)),
        AnsiColor::Indexed(index) => {
            let index = usize::from(index);
            if index < 16 {
                return None;
            }
            if index < 232 {
                let index = index - 16;
                let levels = [0_u8, 95, 135, 175, 215, 255];
                return Some((
                    levels[index / 36],
                    levels[(index % 36) / 6],
                    levels[index % 6],
                ));
            }
            let level = 8 + (index - 232) as u8 * 10;
            Some((level, level, level))
        }
    }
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
    let mut characters = value.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\u{1b}' {
            match characters.peek().copied() {
                Some('[') => {
                    characters.next();
                    for sequence in characters.by_ref() {
                        if ('@'..='~').contains(&sequence) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    characters.next();
                    while let Some(sequence) = characters.next() {
                        if sequence == '\u{7}' {
                            break;
                        }
                        if sequence == '\u{1b}' {
                            if characters.peek() == Some(&'\\') {
                                characters.next();
                            }
                            break;
                        }
                    }
                }
                Some(_) => {
                    characters.next();
                }
                None => {}
            }
            continue;
        }
        if character.is_control() && !matches!(character, '\n' | '\t') {
            continue;
        }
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
    use crate::runtime::storage::transcript::{EntryId, SessionId, SessionMetadata};
    use serde_json::json;

    fn user_entry(parent_id: Option<EntryId>, text: &str) -> SessionEntry {
        SessionEntry {
            id: EntryId::new(),
            parent_id,
            created_at_ms: 0,
            kind: "message".to_owned(),
            data: json!({"type": "user", "payload": text}),
        }
    }

    fn tool_result_entry(
        parent_id: Option<EntryId>,
        tool_name: &str,
        text: &str,
        details: Value,
    ) -> SessionEntry {
        SessionEntry {
            id: EntryId::new(),
            parent_id,
            created_at_ms: 0,
            kind: "message".to_owned(),
            data: json!({
                "type": "tool_result",
                "payload": {
                    "id": "call-1",
                    "content": text,
                    "is_error": false,
                    "replay": {
                        "toolCallId": "call-1",
                        "toolName": tool_name,
                        "content": [{"type": "text", "text": text}],
                        "details": details,
                        "isError": false,
                        "timestamp": 0
                    }
                }
            }),
        }
    }

    fn render_snapshot(entries: Vec<SessionEntry>) -> String {
        let snapshot = SessionSnapshot {
            id: SessionId::new(),
            created_at_ms: 0,
            metadata: SessionMetadata::empty(),
            active_leaf: entries.last().map(|entry| entry.id),
            entries,
        };
        let mut output = Vec::new();
        write_session_html(&snapshot, &mut output).unwrap();
        String::from_utf8(output).unwrap()
    }

    // APFS requires UTF-8 names, so a byte string that is not valid UTF-8 cannot be created.
    #[cfg(all(unix, not(target_os = "macos")))]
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

        let path =
            export_session_html(&snapshot, directory.path(), Some(destination), None).unwrap();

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

        assert!(html.contains(&format!("<a href=\"#entry-{deep_entry}\">")));
        assert!(html.contains(&format!("<a href=\"#entry-{active_leaf}\">")));
        assert!(html.contains("nav-entry active leaf"));
        assert_eq!(html.matches("class=\"nav-entry").count(), 17);
        assert!(html.contains("<p>&lt;fork&gt;</p>"));
        assert!(html.ends_with("</body></html>\n"));
    }

    #[test]
    fn renders_basic_markdown_blocks_and_inline_formatting() {
        let entry = user_entry(
            None,
            "# Heading\n\n**bold** and *italic* and `code` and [link](https://example.com).\n\n- one\n- two\n\n> quoted **text**\n\n```rust\nfn main() { <tag> }\n```",
        );
        let html = render_snapshot(vec![entry]);

        assert!(html.contains("<h1>Heading</h1>"));
        assert!(html.contains("<strong>bold</strong>"));
        assert!(html.contains("<em>italic</em>"));
        assert!(html.contains("<code>code</code>"));
        assert!(
            html.contains("<a href=\"https://example.com\" rel=\"noopener noreferrer\">link</a>")
        );
        assert!(html.contains("<ul><li>one</li><li>two</li></ul>"));
        assert!(html.contains("<blockquote><p>quoted <strong>text</strong></p></blockquote>"));
        assert!(html.contains(
            "<pre class=\"code\"><code class=\"language-rust\">fn main() { &lt;tag&gt; }</code></pre>"
        ));
        assert!(html.contains("default-src 'none'"));
    }

    /// Rendering recurses into quotes, and whoever writes a message decides how
    /// deep they are nested. Running out of stack would end the whole process.
    #[test]
    fn a_deeply_nested_quote_is_exported_with_its_text() {
        let quote = format!("{}end", ">".repeat(100_000));
        let html = render_snapshot(vec![user_entry(None, &quote)]);

        assert!(html.contains("<blockquote>"));
        assert!(html.contains("&gt;end</p>"));
    }

    #[test]
    fn unsafe_markdown_links_are_rendered_as_text() {
        let entry = user_entry(None, "[click](javascript:alert)");
        let html = render_snapshot(vec![entry]);

        assert!(!html.contains("href=\"javascript:"));
        assert!(html.contains("click <span class=\"meta\">(javascript:alert)</span>"));
    }

    #[test]
    fn converts_ansi_styles_and_strips_escape_sequences() {
        let entry = tool_result_entry(
            None,
            "bash",
            "\u{1b}[31mred\u{1b}[0m \u{1b}[1;32mbold green\u{1b}(B\u{1b}[m\u{1b}]0;secret-title\u{7}\u{1b}Pq#0;2;0;0;0\u{1b}\\plain",
            Value::Null,
        );
        let html = render_snapshot(vec![entry]);

        assert!(!html.contains('\u{1b}'));
        assert!(html.contains("ansi-fg-red"));
        assert!(html.contains("ansi-bold"));
        assert!(html.contains("ansi-fg-green"));
        assert!(html.contains("plain"));
        assert!(!html.contains("secret-title"));
        // A charset designer is one sequence: its final byte is not text, and a control string
        // takes its payload with it.
        assert!(!html.contains("Bplain"));
        assert!(!html.contains("q#0;2;0;0;0"));
        assert!(html.contains("<pre class=\"tool-output shell-output\">"));
    }

    #[test]
    fn compaction_entries_render_the_summary_and_token_estimate() {
        let root = user_entry(None, "history");
        let compaction = SessionEntry {
            id: EntryId::new(),
            parent_id: Some(root.id),
            created_at_ms: 0,
            kind: COMPACTION_ENTRY_KIND.to_owned(),
            data: json!({
                "summary": "The checkpoint keeps <this> summary",
                "firstKeptEntryId": root.id.to_string(),
                "tokensBefore": 50_000,
                "details": {"kind": "vanora_compaction_checkpoint"},
                "usage": {"input_tokens": 18000, "cost": {"total": 0.25}},
                "fromHook": false
            }),
        };
        let mut tool = tool_result_entry(Some(compaction.id), "codemode", "Done", Value::Null);
        tool.data["payload"]["replay"]["usage"] = json!({"output": 123, "cost": {"total": 0.125}});
        let html = render_snapshot(vec![root, compaction, tool]);

        // The header reports billed usage across entry types, independently of the context estimate.
        let header = html.split_once("</header>").unwrap().0;
        assert!(header.contains("18123"));
        assert!(header.contains("$0.375"));
        assert!(html.contains("The checkpoint keeps &lt;this&gt; summary"));
        assert!(!html.contains("<div class=\"content\"><div class=\"content\">"));
    }

    #[test]
    fn renders_tool_specific_result_views() {
        let read = tool_result_entry(None, "read", "line one\nline two", Value::Null);
        let write = tool_result_entry(
            Some(read.id),
            "write",
            "Successfully wrote to src/main.rs",
            Value::Null,
        );
        let edit = tool_result_entry(
            Some(write.id),
            "edit",
            "Successfully replaced 1 block(s) in src/main.rs.",
            json!({
                "diff": "@@ -1 +1 @@\n-old line\n+new line\n context",
                "editDiff": {
                    "path": "src/main.rs",
                    "replacementCount": 1,
                    "addedLines": 1,
                    "removedLines": 1
                }
            }),
        );
        let bash = tool_result_entry(
            Some(edit.id),
            "bash",
            "$ cargo test\nall tests passed",
            Value::Null,
        );
        let html = render_snapshot(vec![read, write, edit, bash]);

        assert!(html.contains("read-output"));
        assert!(html.contains("line one\nline two"));
        assert!(html.contains("tool-success"));
        assert!(html.contains("Edit <code>src/main.rs</code>"));
        assert!(html.contains("diff-add"));
        assert!(html.contains("+new line"));
        assert!(html.contains("diff-remove"));
        assert!(html.contains("-old line"));
        assert!(html.contains("diff-context"));
        assert!(html.contains(" context"));
        assert!(html.contains("shell-output"));
        assert!(html.contains("$ cargo test\nall tests passed"));
        assert!(html.contains("Tool: read"));
        assert!(!html.contains("\"diff\":"));
    }

    #[test]
    fn ansi_escape_before_multibyte_utf8_does_not_panic() {
        let entry = tool_result_entry(
            None,
            "bash",
            "\u{1b}中 before\u{1b}中after \u{1b}[31mred\u{1b}中\u{1b}[0mok",
            Value::Null,
        );
        let html = render_snapshot(vec![entry]);
        // The escape before the wide character is not a sequence: only itself is dropped.
        assert!(!html.contains('\u{1b}'));
        assert!(html.contains("before中after"));
        assert!(html.contains("red"));
        assert!(html.contains("ok"));
    }
}
