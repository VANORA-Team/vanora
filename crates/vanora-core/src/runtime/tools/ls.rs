//! `ls` tool: directory listing.

use super::{
    MAX_SEARCH_OUTPUT_BYTES, append_notices, format_size, number_arg, truncate_to_complete_lines,
};
use crate::runtime::{
    CancellationToken,
    tool_fs::{ToolPath, ToolWorkspace},
};
use anyhow::{Result, bail};
use serde_json::Value;
use std::path::Path;

pub(super) async fn list_directory(
    input: &Value,
    workspace: &ToolWorkspace,
    cancellation: &CancellationToken,
) -> Result<String> {
    let input_path = input.get("path").and_then(Value::as_str).unwrap_or(".");
    let path = workspace
        .file_system
        .resolve_existing(&workspace.root, input_path)
        .await?;
    super::ensure_target_not_protected(&path)?;
    if !workspace.file_system.is_directory(&path).await? {
        return Err(not_a_directory(&path));
    }
    let effective_limit = number_arg(input, "limit")?
        .unwrap_or(500.0)
        .floor()
        .max(1.0)
        .min(usize::MAX as f64) as usize;
    let (mut names, _) = workspace
        .file_system
        .read_directory_names(&path, usize::MAX, cancellation)
        .await?;
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }
    names.sort_by_cached_key(|name| name.to_lowercase());
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }

    let mut results = Vec::new();
    let mut entry_limit_reached = false;
    let mut total_bytes = 0usize;
    for name in names {
        if cancellation.is_cancelled() {
            bail!("Operation aborted");
        }
        if results.len() >= effective_limit {
            entry_limit_reached = true;
            break;
        }
        // Pi stats only the entries it is about to show and skips entries whose
        // metadata cannot be read.
        let entry_path = workspace.file_system.join_path(&path, &name);
        let is_directory = match workspace.file_system.is_directory(&entry_path).await {
            Ok(is_directory) => is_directory,
            Err(_) => continue,
        };
        let name = if is_directory {
            format!("{name}/")
        } else {
            name
        };
        total_bytes =
            total_bytes.saturating_add(name.len() + if results.is_empty() { 0 } else { 1 });
        results.push(name);
    }
    if results.is_empty() {
        return Ok("(empty directory)".to_owned());
    }

    let mut output = results.join("\n");
    let byte_truncated = total_bytes > MAX_SEARCH_OUTPUT_BYTES;
    truncate_to_complete_lines(&mut output, MAX_SEARCH_OUTPUT_BYTES);
    let mut notices = Vec::new();
    if entry_limit_reached {
        notices.push(format!("{effective_limit} entries limit reached"));
    }
    if byte_truncated {
        notices.push(format!(
            "{} limit reached",
            format_size(MAX_SEARCH_OUTPUT_BYTES)
        ));
    }
    append_notices(&mut output, &notices);
    Ok(output)
}

/// Explain that a tool which needs a directory was given a file.
pub(super) fn not_a_directory(path: &ToolPath) -> anyhow::Error {
    anyhow::anyhow!(
        "Not a directory: {} is a file. Use read to view it.",
        dunce::simplified(Path::new(path.as_str())).display()
    )
}
