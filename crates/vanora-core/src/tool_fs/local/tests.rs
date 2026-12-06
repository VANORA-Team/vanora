use super::super::ToolWorkspace;
use super::*;
#[tokio::test]
async fn resolve_for_write_accepts_at_prefix_and_unicode_spaces() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let target = root.join("unicode name.txt");
    fs::write(&target, "content").await?;
    let file_system = LocalToolFileSystem::default();
    let root = ToolPath::new(root.to_string_lossy().into_owned());
    let resolved = file_system
        .resolve_for_write(&root, "@unicode\u{00a0}name.txt")
        .await?;
    assert_eq!(resolved.as_str(), target.canonicalize()?.to_string_lossy());
    Ok(())
}

#[tokio::test]
async fn file_access_controls_paths_outside_the_workspace() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("workspace");
    fs::create_dir(&root).await?;
    let outside = directory.path().join("outside.txt");
    fs::write(&outside, "outside").await?;
    let workspace = ToolWorkspace::local(&root)?;
    let outside_path = outside.to_string_lossy().into_owned();
    assert!(
        workspace
            .file_system
            .resolve_existing(&workspace.root, &outside_path)
            .await
            .is_err()
    );
    workspace.set_file_access(true, true);
    assert!(
        workspace
            .file_system
            .resolve_existing(&workspace.root, &outside_path)
            .await
            .is_ok()
    );
    let written = directory.path().join("written.txt");
    assert!(
        workspace
            .file_system
            .resolve_for_write(&workspace.root, &written.to_string_lossy())
            .await
            .is_ok()
    );
    workspace.set_file_access(false, false);
    assert!(
        workspace
            .file_system
            .resolve_existing(&workspace.root, &outside_path)
            .await
            .is_err()
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn a_symlinked_parent_cannot_redirect_a_write_outside_the_workspace() -> Result<()> {
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir()?;
    let base = directory.path().canonicalize()?;
    let root = base.join("workspace");
    let outside = base.join("outside");
    fs::create_dir(&root).await?;
    fs::create_dir(&outside).await?;
    fs::write(outside.join("existing.txt"), "outside\n").await?;
    symlink(&outside, root.join("link"))?;

    let workspace = ToolWorkspace::local(&root)?;
    workspace.set_file_access(true, true);

    // A lexically inside path must stay canonically contained even when the
    // approval policy could grant an outside write. The symlink makes the
    // new-file and overwrite destinations canonical outside paths.
    for path in ["link/new.txt", "link/existing.txt"] {
        let error = workspace
            .file_system
            .resolve_for_write(&workspace.root, path)
            .await
            .map(|_| ())
            .expect_err("a symlinked parent must not resolve outside the workspace");
        assert!(
            error
                .to_string()
                .contains("path escapes the working directory"),
            "{path}: {error}"
        );
    }
    assert!(!outside.join("new.txt").exists());
    assert_eq!(
        fs::read_to_string(outside.join("existing.txt")).await?,
        "outside\n"
    );
    Ok(())
}

#[tokio::test]
async fn walk_entries_applies_gitignore_outside_a_git_repository() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    assert!(!root.join(".git").exists());
    fs::write(root.join(".gitignore"), "ignored.txt\n").await?;
    fs::write(root.join("ignored.txt"), "ignored").await?;
    fs::write(root.join("kept.txt"), "kept").await?;

    let file_system = LocalToolFileSystem::default();
    let root = ToolPath::new(root.to_string_lossy().into_owned());
    let walk = file_system.walk_entries(&root, 100).await?;
    let paths = walk
        .entries
        .iter()
        .map(|entry| entry.relative_path.as_str())
        .collect::<Vec<_>>();
    assert!(paths.contains(&"kept.txt"), "walked paths: {paths:?}");
    assert!(!paths.contains(&"ignored.txt"), "walked paths: {paths:?}");
    Ok(())
}

#[tokio::test]
async fn walk_stream_delivers_every_batched_entry_before_finishing() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let file_count = WALK_STREAM_BATCH_ENTRIES * 2 + 7;
    for index in 0..file_count {
        fs::write(root.join(format!("file-{index:04}.txt")), "content").await?;
    }
    let file_system = LocalToolFileSystem::default();
    let root = ToolPath::new(root.to_string_lossy().into_owned());
    let cancellation = CancellationToken::new();

    for (max_entries, expected_entries, expected_truncated) in [
        (file_count + 1, file_count, false),
        (
            WALK_STREAM_BATCH_ENTRIES + 3,
            WALK_STREAM_BATCH_ENTRIES + 3,
            true,
        ),
    ] {
        let mut stream = file_system.walk_entries_stream(&root, max_entries, &cancellation);
        let mut entries = 0usize;
        let mut finished = None;
        while let Some(event) = stream.next().await {
            match event? {
                ToolWalkStreamEvent::Entry(_) => {
                    assert!(finished.is_none(), "entry after the walk finished");
                    entries += 1;
                }
                ToolWalkStreamEvent::Finished { truncated } => finished = Some(truncated),
            }
        }
        assert_eq!(entries, expected_entries);
        assert_eq!(finished, Some(expected_truncated));
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn leaf_symlink_swap_in_local_write_is_rejected() -> Result<()> {
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir()?;
    let base = directory.path().canonicalize()?;
    let root = base.join("workspace");
    let outside = base.join("outside");
    fs::create_dir(&root).await?;
    fs::create_dir(&outside).await?;
    let victim = outside.join("victim.txt");
    fs::write(&victim, "original").await?;

    let workspace = ToolWorkspace::local(&root)?;
    workspace.set_file_access(true, true);
    let files = &workspace.file_system;

    let target = files
        .resolve_for_write(&workspace.root, "notes.txt")
        .await?;
    files.prepare_write(&workspace.root, &target).await?;
    files.write(&target, b"initial".to_vec()).await?;
    assert_eq!(files.read_text(&target).await?, "initial");

    // Swap the verified regular file for a symlink before writing or reading.
    files.verify_write(&workspace.root, &target).await?;
    fs::remove_file(root.join("notes.txt")).await?;
    symlink(&victim, root.join("notes.txt"))?;
    assert!(files.write(&target, b"pwned".to_vec()).await.is_err());
    assert!(files.read_text(&target).await.is_err());
    assert_eq!(fs::read_to_string(&victim).await?, "original");

    // Swap a previously absent leaf for a symlink before creation.
    let fresh = files
        .resolve_for_write(&workspace.root, "fresh.txt")
        .await?;
    files.prepare_write(&workspace.root, &fresh).await?;
    symlink(&victim, root.join("fresh.txt"))?;
    assert!(files.write(&fresh, b"pwned".to_vec()).await.is_err());
    assert_eq!(fs::read_to_string(&victim).await?, "original");

    // Swap a parent directory for a symlink after verification.
    let nested = files
        .resolve_for_write(&workspace.root, "sub/file.txt")
        .await?;
    files.prepare_write(&workspace.root, &nested).await?;
    fs::remove_dir(root.join("sub")).await?;
    symlink(&outside, root.join("sub"))?;
    assert!(files.write(&nested, b"pwned".to_vec()).await.is_err());
    assert!(!outside.join("file.txt").exists());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_into_project_config_is_rejected_by_resolve_for_write() -> Result<()> {
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?.join("workspace");
    fs::create_dir_all(root.join(".vanora")).await?;
    fs::write(root.join(".vanora/mcp.json"), "{}\n").await?;
    symlink(".vanora", root.join("cfg"))?;
    symlink(".vanora/mcp.json", root.join("alias.json"))?;

    let workspace = ToolWorkspace::local(&root)?;
    workspace.set_file_access(true, true);

    for path in ["cfg/mcp.json", "cfg/new.json", "alias.json"] {
        let error = workspace
            .file_system
            .resolve_for_write(&workspace.root, path)
            .await
            .err()
            .unwrap_or_else(|| panic!("{path} must not resolve into .vanora"));
        assert!(error.to_string().contains(".vanora"), "{path}: {error}");
    }

    // Explicitly naming `.vanora` still resolves so approved OutsideSandbox edits work.
    let explicit = workspace
        .file_system
        .resolve_for_write(&workspace.root, ".vanora/mcp.json")
        .await?;
    assert_eq!(
        explicit.as_str(),
        root.join(".vanora/mcp.json").to_string_lossy()
    );
    Ok(())
}

/// A named pipe must be refused before the open, because opening one for
/// reading blocks until a writer appears.
#[cfg(unix)]
#[tokio::test]
async fn reading_a_named_pipe_is_refused_without_waiting_for_a_writer() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let fifo = root.join("pipe");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .with_context(|| "create test pipe")?;
    anyhow::ensure!(status.success(), "mkfifo {} failed", fifo.display());
    let workspace = ToolWorkspace::local(&root)?;
    let result = workspace
        .file_system
        .open_read(&ToolPath::new(fifo.to_string_lossy().into_owned()))
        .await;
    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("a named pipe must be refused"),
    };
    assert!(error.to_string().contains("named pipe"), "{error:#}");
    Ok(())
}
