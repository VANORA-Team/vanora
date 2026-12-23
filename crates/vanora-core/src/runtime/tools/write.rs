//! `write` tool: file creation and overwrite.

use super::{ensure_target_not_protected, string_arg};
use crate::runtime::{
    CancellationToken,
    tool_fs::{ToolFileSystem, ToolPath, ToolWorkspace},
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Debug)]
pub(super) struct WriteFileOutput {
    pub(super) content: String,
    pub(super) details: Option<Value>,
}

pub(super) async fn write_file(
    input: &Value,
    workspace: &ToolWorkspace,
    cancellation: &CancellationToken,
) -> Result<WriteFileOutput> {
    let path_arg = string_arg(input, "path")?;
    let content = string_arg(input, "content")?;
    let path = workspace
        .file_system
        .resolve_for_write(&workspace.root, path_arg)
        .await?;
    ensure_target_not_protected(&path)?;
    workspace.check_target(path_arg, &path)?;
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
    let previous = workspace
        .editor_write_base(&path, None, cancellation)
        .await?;
    let details = previous.and_then(|previous| {
        editor_diff(&path, previous.as_deref(), content).map(|diff| json!({"editDiff": diff}))
    });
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
    Ok(WriteFileOutput {
        content: format!("Successfully wrote to {path_arg}"),
        details,
    })
}

pub(super) fn editor_diff(path: &ToolPath, previous: Option<&str>, current: &str) -> Option<Value> {
    const MAX_DIFF_BYTES: usize = 64 * 1024;
    (previous.map_or(0, str::len) + current.len() <= MAX_DIFF_BYTES)
        .then(|| json!({"path": path.as_str(), "oldText": previous, "newText": current}))
}

/// Write one already-resolved path while the caller keeps its mutation lock.
///
/// The lock is moved into a worker so it stays held until the write settles,
/// whether or not the awaiting caller is dropped.
pub(super) async fn write_file_with_guard(
    workspace: &ToolWorkspace,
    path: &crate::runtime::tool_fs::ToolPath,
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
        write_owned(
            file_system,
            root,
            path,
            contents,
            create_parent_directories,
            cancellation,
        )
        .await
    })
    .await
    .context("file write worker failed")??;
    Ok(())
}

/// Write a resolved path for a caller that already holds every lock it needs.
///
/// `create_parent_directories` selects between creating a destination that may
/// not exist yet and rechecking one that must, so an in-place rewrite cannot
/// recreate a vanished parent or follow a symlink swapped in after resolution.
pub(super) async fn write_resolved(
    workspace: &ToolWorkspace,
    path: &ToolPath,
    contents: Vec<u8>,
    create_parent_directories: bool,
    cancellation: &CancellationToken,
) -> Result<()> {
    write_owned(
        Arc::clone(&workspace.file_system),
        workspace.root.clone(),
        path.clone(),
        contents,
        create_parent_directories,
        cancellation.clone(),
    )
    .await
}

async fn write_owned(
    file_system: Arc<dyn ToolFileSystem>,
    root: ToolPath,
    path: ToolPath,
    contents: Vec<u8>,
    create_parent_directories: bool,
    cancellation: CancellationToken,
) -> Result<()> {
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }
    if create_parent_directories {
        file_system.prepare_write(&root, &path).await?;
    } else {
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
}
