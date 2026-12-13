//! Workspace path completion shared by local and remote frontends.

use std::{
    cmp::Reverse,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use crate::protocol::WorkspacePathCompletion;
use anyhow::{Result, bail};
use tokio::sync::Mutex;

use crate::runtime::{LocalToolFileSystem, ToolFileSystem, ToolPath};

const MAX_WALK_ENTRIES: usize = 20_000;
const MAX_SUGGESTIONS: usize = 20;
const MAX_PATH_BYTES: usize = 4096;
const CACHE_TTL: Duration = Duration::from_secs(2);

struct CachedWorkspacePaths {
    root: PathBuf,
    walked_at: Instant,
    entries: Arc<[WorkspacePathCompletion]>,
}

// Keep repeated keystrokes cheap and serialize cache misses so simultaneous
// clients do not start independent walks of the same workspace.
static WORKSPACE_PATHS: Mutex<Option<CachedWorkspacePaths>> = Mutex::const_new(None);

fn is_relative_path(path: &str) -> bool {
    path.len() <= MAX_PATH_BYTES
        && !path.starts_with(['/', '~'])
        && !path.contains('\\')
        && path.as_bytes().get(1) != Some(&b':')
        && !path.chars().any(char::is_control)
        && Path::new(path)
            .components()
            .all(|component| matches!(component, Component::CurDir | Component::Normal(_)))
}

async fn workspace_paths(root: &Path) -> Result<Arc<[WorkspacePathCompletion]>> {
    let mut cache = WORKSPACE_PATHS.lock().await;
    // Roots are canonicalized when a session opens. A replacement symlink
    // must not take a completion walk to a different workspace.
    if tokio::fs::canonicalize(root).await? != root {
        bail!("completion workspace changed");
    }
    if let Some(cache) = cache.as_ref()
        && cache.root == root
        && cache.walked_at.elapsed() < CACHE_TTL
    {
        return Ok(Arc::clone(&cache.entries));
    }
    let workspace = ToolPath::new(root.to_string_lossy().into_owned());
    let walk = LocalToolFileSystem::default()
        .walk_entries(&workspace, MAX_WALK_ENTRIES)
        .await?;
    if tokio::fs::canonicalize(root).await? != root {
        bail!("completion workspace changed");
    }
    let entries: Arc<[_]> = walk
        .entries
        .into_iter()
        .filter(|entry| !entry.is_symlink && is_relative_path(&entry.relative_path))
        .map(|entry| WorkspacePathCompletion {
            path: entry.relative_path,
            is_directory: entry.is_directory,
        })
        .collect();
    *cache = Some(CachedWorkspacePaths {
        root: root.to_path_buf(),
        walked_at: Instant::now(),
        entries: Arc::clone(&entries),
    });
    Ok(entries)
}

/// Complete a relative path prefix within a canonical session working directory.
/// The workspace walk honors ignore files and avoids following symlinks.
pub async fn complete_workspace_paths(
    root: &Path,
    prefix: &str,
) -> Result<Vec<WorkspacePathCompletion>> {
    if !is_relative_path(prefix) {
        return Ok(Vec::new());
    }
    let (display_base, query) = prefix
        .rsplit_once('/')
        .map_or((String::new(), prefix), |(directory, query)| {
            (format!("{directory}/"), query)
        });
    let search_base = display_base.trim_start_matches("./");
    let query_lower = query.to_lowercase();
    let case_sensitive = query.chars().any(char::is_uppercase);
    let entries = workspace_paths(root).await?;
    let mut matches = Vec::new();
    for entry in entries.iter() {
        let Some(relative_path) = entry.path.strip_prefix(search_base) else {
            continue;
        };
        if relative_path.is_empty() {
            continue;
        }
        let basename = relative_path.rsplit('/').next().unwrap_or(relative_path);
        let lower_name = basename.to_lowercase();
        let matches_query = if case_sensitive {
            basename.contains(query)
        } else {
            lower_name.contains(&query_lower)
        };
        if !matches_query {
            continue;
        }
        let score = (if query_lower.is_empty() {
            1
        } else if lower_name == query_lower {
            100
        } else if lower_name.starts_with(&query_lower) {
            80
        } else if lower_name.contains(&query_lower) {
            50
        } else if relative_path.to_lowercase().contains(&query_lower) {
            30
        } else {
            0
        }) + if entry.is_directory { 10 } else { 0 };
        let path = format!("{display_base}{relative_path}");
        let depth = relative_path.matches('/').count();
        matches.push((
            Reverse(score),
            depth,
            path.len(),
            WorkspacePathCompletion {
                path,
                is_directory: entry.is_directory,
            },
        ));
    }
    matches.sort_by(|left, right| {
        (&left.0, &left.1, &left.2, &left.3.path).cmp(&(
            &right.0,
            &right.1,
            &right.2,
            &right.3.path,
        ))
    });
    if matches.is_empty() {
        return Ok(Vec::new());
    }
    matches.truncate(MAX_SUGGESTIONS);
    let root = root.to_path_buf();
    Ok(tokio::task::spawn_blocking(move || {
        matches
            .into_iter()
            .filter_map(|(_, _, _, entry)| verify_candidate(&root, entry))
            .collect()
    })
    .await?)
}

fn verify_candidate(
    root: &Path,
    mut entry: WorkspacePathCompletion,
) -> Option<WorkspacePathCompletion> {
    // The walk and cache are name indexes. Resolve the few selected paths
    // before returning them, since a directory can move during a walk.
    let candidate = root.join(&entry.path);
    let canonical = candidate.canonicalize().ok()?;
    let canonical_relative = canonical.strip_prefix(root).ok()?;
    if canonical_relative != candidate.strip_prefix(root).ok()? {
        return None;
    }
    let kind = std::fs::symlink_metadata(&candidate).ok()?.file_type();
    if !kind.is_dir() && !kind.is_file() {
        return None;
    }
    entry.is_directory = kind.is_dir();
    Some(entry)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn workspace_completions_rank_and_bound_relative_matches() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        std::fs::create_dir_all(root.join("src/nested"))?;
        for name in [
            "src/readme",
            "src/ReadMore",
            "src/nested/readme",
            "src/read-secret",
        ] {
            std::fs::write(root.join(name), "")?;
        }
        std::fs::write(root.join(".ignore"), "read-secret\n")?;
        for index in 0..(MAX_SUGGESTIONS + 1) {
            std::fs::write(root.join(format!("budget-{index}")), "")?;
        }
        assert_eq!(
            complete_workspace_paths(&root, "budget").await?.len(),
            MAX_SUGGESTIONS
        );

        let entries = complete_workspace_paths(&root, "./src/read").await?;
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            ["./src/readme", "./src/ReadMore", "./src/nested/readme"],
        );
        let entries = complete_workspace_paths(&root, "src/Read").await?;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "src/ReadMore");
        let other = tempfile::tempdir()?;
        let other_root = other.path().canonicalize()?;
        assert!(
            complete_workspace_paths(&other_root, "./src/read")
                .await?
                .is_empty()
        );
        for prefix in [
            "../read",
            "/read",
            "src/..",
            "C:read",
            "C:/read",
            "\\\\host\\read",
            "~/read",
        ] {
            assert!(complete_workspace_paths(&root, prefix).await?.is_empty());
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn completion_does_not_walk_symlinks_or_a_replaced_workspace() -> Result<()> {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?.join("workspace");
        let outside = directory.path().canonicalize()?.join("outside");
        std::fs::create_dir(&root)?;
        std::fs::create_dir(&outside)?;
        std::fs::write(outside.join("private"), "")?;
        symlink(&outside, root.join("shortcut"))?;
        assert!(complete_workspace_paths(&root, "").await?.is_empty());
        let cached = root.join("cached");
        std::fs::write(&cached, "")?;
        // Populate a fresh index and then replace its only candidate with a
        // link before the next query can use that index.
        let other = tempfile::tempdir()?;
        let other_root = other.path().canonicalize()?;
        assert!(
            complete_workspace_paths(&other_root, "cached")
                .await?
                .is_empty()
        );
        assert_eq!(complete_workspace_paths(&root, "cached").await?.len(), 1);
        let candidate = WorkspacePathCompletion {
            path: "cached".to_owned(),
            is_directory: false,
        };
        assert_eq!(
            verify_candidate(&root, candidate.clone()),
            Some(candidate.clone())
        );
        std::fs::remove_file(&cached)?;
        symlink(outside.join("private"), &cached)?;
        assert_eq!(verify_candidate(&root, candidate), None);
        assert!(complete_workspace_paths(&root, "cached").await?.is_empty());
        std::fs::rename(&root, root.with_extension("old"))?;
        symlink(outside, &root)?;
        assert!(complete_workspace_paths(&root, "").await.is_err());
        Ok(())
    }
}
