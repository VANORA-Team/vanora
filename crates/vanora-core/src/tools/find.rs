//! `find` tool: glob based file discovery.

use super::{
    MAX_SEARCH_OUTPUT_BYTES, MAX_SEARCH_WALK_ENTRIES, append_notices, format_size,
    normalize_glob_pattern, number_arg, string_arg, truncate_to_complete_lines,
};
use crate::{
    CancellationToken,
    tool_fs::{ToolWalkAction, ToolWorkspace},
};
use anyhow::{Context, Result, bail};
use globset::{GlobBuilder, GlobMatcher};
use serde_json::Value;
use std::path::Path;

pub(super) async fn find_files(
    input: &Value,
    workspace: &ToolWorkspace,
    cancellation: &CancellationToken,
) -> Result<String> {
    let pattern = string_arg(input, "pattern")?;
    let input_path = input.get("path").and_then(Value::as_str).unwrap_or(".");
    let root = workspace
        .file_system
        .resolve_existing(&workspace.root, input_path)
        .await?;
    if !workspace.file_system.is_directory(&root).await? {
        bail!("Not a directory: {input_path}");
    }
    let (matcher, match_basename) = find_glob_matcher(pattern)?;
    let effective_limit = number_arg(input, "limit")?
        .unwrap_or(1000.0)
        .floor()
        .max(1.0)
        .min(usize::MAX as f64) as usize;
    let mut matched_count = 0usize;
    let walk_cancellation = cancellation.clone();
    let walk = workspace
        .file_system
        .walk_entries_until(
            &root,
            MAX_SEARCH_WALK_ENTRIES,
            Box::new(move |entry| {
                if walk_cancellation.is_cancelled() {
                    return ToolWalkAction::Stop;
                }
                let candidate = if match_basename {
                    entry
                        .relative_path
                        .rsplit('/')
                        .next()
                        .unwrap_or(&entry.relative_path)
                } else {
                    &entry.relative_path
                };
                if !matcher.is_match(candidate) {
                    return ToolWalkAction::Skip;
                }
                if matched_count >= effective_limit {
                    return ToolWalkAction::Stop;
                }
                matched_count += 1;
                ToolWalkAction::Include
            }),
        )
        .await?;
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }

    let result_limit_reached = walk.visitor_stopped;
    let scan_truncated = walk.truncated;
    let results = walk
        .entries
        .into_iter()
        .map(|entry| entry.relative_path)
        .collect::<Vec<_>>();
    let total_bytes = results
        .iter()
        .enumerate()
        .fold(0usize, |total, (index, path)| {
            total.saturating_add(path.len() + if index == 0 { 0 } else { 1 })
        });
    if results.is_empty() {
        if scan_truncated {
            return Ok(format!(
                "No files found matching pattern\n\n[search stopped after {MAX_SEARCH_WALK_ENTRIES} filesystem entries; narrow the path or pattern]"
            ));
        }
        return Ok("No files found matching pattern".to_owned());
    }

    let mut output = results.join("\n");
    let byte_truncated = total_bytes > MAX_SEARCH_OUTPUT_BYTES;
    truncate_to_complete_lines(&mut output, MAX_SEARCH_OUTPUT_BYTES);
    let mut notices = Vec::new();
    if result_limit_reached {
        notices.push(format!("{effective_limit} results limit reached"));
    }
    if byte_truncated {
        notices.push(format!(
            "{} limit reached",
            format_size(MAX_SEARCH_OUTPUT_BYTES)
        ));
    }
    if scan_truncated {
        notices.push(format!(
            "search stopped after {MAX_SEARCH_WALK_ENTRIES} filesystem entries; narrow the path or pattern"
        ));
    }
    append_notices(&mut output, &notices);
    Ok(output)
}

fn find_glob_matcher(pattern: &str) -> Result<(GlobMatcher, bool)> {
    let pattern = normalize_glob_pattern(pattern);
    if Path::new(&pattern).is_absolute() {
        bail!("find pattern must be relative to the search directory");
    }
    let match_basename = !pattern.contains('/');
    let ignore_case = pattern.to_lowercase() == pattern;
    let matcher = GlobBuilder::new(&pattern)
        .literal_separator(true)
        .case_insensitive(ignore_case)
        .build()
        .context("invalid find glob pattern")?
        .compile_matcher();
    Ok((matcher, match_basename))
}
