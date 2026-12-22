//! `find` tool: glob based file discovery.

use super::{
    MAX_SEARCH_OUTPUT_BYTES, MAX_SEARCH_WALK_ENTRIES, append_notices, format_size,
    normalize_glob_pattern, number_arg, string_arg, truncate_to_complete_lines,
};
use crate::runtime::{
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
    super::ensure_target_not_protected(&root)?;
    if !workspace.file_system.is_directory(&root).await? {
        return Err(super::ls::not_a_directory(&root));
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
    // The glob matches below the search folder, but results are spelled for the
    // other file tools, which resolve paths from the working directory.
    let results = walk
        .entries
        .iter()
        .map(|entry| {
            workspace
                .file_system
                .display_path(&workspace.root, &entry.path)
        })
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
                "No files found matching pattern\n\n[search stopped after {MAX_SEARCH_WALK_ENTRIES} filesystem entries]"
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
            "search stopped after {MAX_SEARCH_WALK_ENTRIES} filesystem entries"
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn find_files_rejects_symlink_into_git_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git/refs")).unwrap();
        std::fs::write(dir.path().join(".git/refs/secret"), "x").unwrap();
        std::os::unix::fs::symlink(dir.path().join(".git"), dir.path().join("gitsym")).unwrap();
        let workspace = ToolWorkspace::local(dir.path()).unwrap();
        let err = find_files(
            &json!({"path": "gitsym/refs", "pattern": "*"}),
            &workspace,
            &CancellationToken::new(),
        )
        .await
        .expect_err("find must reject symlink targeting .git");
        assert!(
            format!("{err:#}").contains("protected"),
            "unexpected error: {err:#}"
        );
    }
}
