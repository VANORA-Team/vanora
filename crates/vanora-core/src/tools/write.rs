//! `write` tool: file creation and overwrite.

use super::{ensure_target_not_protected, string_arg};
use crate::{CancellationToken, tool_fs::ToolWorkspace};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::sync::Arc;

pub(super) async fn write_file(
    input: &Value,
    workspace: &ToolWorkspace,
    cancellation: &CancellationToken,
) -> Result<String> {
    let path_arg = string_arg(input, "path")?;
    let content = string_arg(input, "content")?;
    let path = workspace
        .file_system
        .resolve_for_write(&workspace.root, path_arg)
        .await?;
    ensure_target_not_protected(&path)?;
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }
    let write_guard = tokio::select! {
        biased;
        _ = cancellation.cancelled() => bail!("Operation aborted"),
        guard = workspace.lock_path(&path) => guard,
    };
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }
    write_file_with_guard(
        workspace,
        &path,
        content.as_bytes().to_vec(),
        write_guard,
        cancellation,
        true,
    )
    .await?;
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }
    Ok(format!("Successfully wrote to {path_arg}"))
}

pub(super) async fn write_file_with_guard(
    workspace: &ToolWorkspace,
    path: &crate::tool_fs::ToolPath,
    contents: Vec<u8>,
    write_guard: tokio::sync::OwnedMutexGuard<()>,
    cancellation: &CancellationToken,
    create_parent_directories: bool,
) -> Result<()> {
    let file_system = Arc::clone(&workspace.file_system);
    let root = workspace.root.clone();
    let path = path.clone();
    let cancellation = cancellation.clone();
    tokio::spawn(async move {
        let _write_guard = write_guard;
        if cancellation.is_cancelled() {
            bail!("Operation aborted");
        }
        if create_parent_directories {
            file_system.prepare_write(&root, &path).await?;
        } else {
            // In-place edits must not recreate a vanished parent or follow a
            // symlink swapped in after path resolution.
            file_system.verify_write(&root, &path).await?;
        }
        if cancellation.is_cancelled() {
            bail!("Operation aborted");
        }
        file_system
            .write(&path, contents)
            .await
            .with_context(|| format!("write {}", path.as_str()))?;
        if cancellation.is_cancelled() {
            bail!("Operation aborted");
        }
        Ok(())
    })
    .await
    .context("file write worker failed")??;
    Ok(())
}
