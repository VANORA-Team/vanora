//! Native path normalization and workspace containment.

use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};

/// A path that does not exist, as the model spelled it.
///
/// The message says nothing about what does exist nearby, because only the
/// layer that runs a tool knows which paths the session's rules let it name.
#[derive(Debug, thiserror::Error)]
#[error("path not found: {0}")]
pub(crate) struct PathNotFound(pub(crate) String);

pub(crate) fn task_path_within_checkout(cwd: &Path, checkout: &Path, input: &str) -> bool {
    starts_with_native(
        &normalize_absolute_path(&resolve_path(cwd, input)),
        checkout,
    )
}

/// Give an absolute tool path the same policy name as its workspace-relative
/// spelling. Keep paths with parent traversal on the outside approval route.
pub(crate) fn workspace_relative_absolute_path(root: &Path, input: &str) -> Option<PathBuf> {
    let input = normalize_tool_path_with_home(input, None);
    let path = dunce::simplified(Path::new(&input));
    if !path.is_absolute() {
        return None;
    }
    let relative = path.strip_prefix(dunce::simplified(root)).ok()?;
    relative
        .components()
        .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
        // Keep a literal leading `@` in the relative name from being stripped
        // again by the permission rule matcher.
        .then(|| Path::new(".").join(relative))
}

/// The name below `root` of the file that `input` opens in the folder `cwd` when
/// no link is on the way, or `None` when that is outside `root`.
///
/// Deny and ask rules have to recognize a file under every spelling, so this
/// follows `..` and `~`, and ignores the letter case of `root` where the system
/// does. [`workspace_relative_absolute_path`] stays strict for everything that
/// grants access.
pub(crate) fn resolved_workspace_path(cwd: &Path, root: &Path, input: &str) -> Option<PathBuf> {
    let path = normalize_absolute_path(&resolve_path(cwd, input));
    let root = normalize_absolute_path(root);
    // A Windows path that has no short form keeps its `\\?\` prefix.
    path_below(&path, &root)
        .or_else(|| path_below(dunce::simplified(&path), dunce::simplified(&root)))
}

fn path_below(path: &Path, root: &Path) -> Option<PathBuf> {
    let mut below = path.components();
    for expected in root.components() {
        let found = below.next()?;
        let same = found == expected
            || cfg!(any(windows, target_os = "macos"))
                && found.as_os_str().to_string_lossy().to_lowercase()
                    == expected.as_os_str().to_string_lossy().to_lowercase();
        if !same {
            return None;
        }
    }
    Some(Path::new(".").join(below.as_path()))
}

pub(super) fn starts_with_native(path: &Path, root: &Path) -> bool {
    dunce::simplified(path).starts_with(dunce::simplified(root))
}

pub(super) fn path_in_project_config(path: &Path, root: &Path) -> bool {
    let Ok(relative) = dunce::simplified(path).strip_prefix(dunce::simplified(root)) else {
        return false;
    };
    relative.components().any(|component| {
        matches!(
            component,
            Component::Normal(name)
                if crate::runtime::permissions::finds_folder(name, ".vanora")
        )
    })
}

pub(super) fn ensure_inside_task(path: &Path, checkout: &Path) -> Result<()> {
    anyhow::ensure!(
        starts_with_native(path, checkout),
        "path escapes the Host task checkout: {}",
        path.display()
    );
    Ok(())
}

pub(super) fn checked_task_read(path: &Path, checkout: &Path) -> Result<PathBuf> {
    ensure_inside_task(path, checkout)?;
    let canonical = path
        .canonicalize()
        .with_context(|| format!("resolve {}", path.display()))?;
    ensure_inside_task(&canonical, checkout)?;
    Ok(canonical)
}

pub(super) fn resolve_path(root: &Path, path: &str) -> PathBuf {
    let path = normalize_tool_path(path);
    let path = Path::new(&path);
    if path.is_absolute() {
        path.to_owned()
    } else {
        root.join(path)
    }
}

/// Normalize the path forms Pi accepts before containment is checked: Unicode
/// space variants, a leading `@` from CLI-style file arguments, and `~` home
/// expansion.
fn normalize_tool_path(input: &str) -> String {
    normalize_tool_path_with_home(input, home_directory().as_deref())
}

fn normalize_tool_path_with_home(input: &str, home: Option<&Path>) -> String {
    let mut normalized = input
        .chars()
        .map(|ch| {
            if matches!(
                ch,
                '\u{00a0}' | '\u{2000}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}'
            ) {
                ' '
            } else {
                ch
            }
        })
        .collect::<String>();
    if normalized.starts_with('@') {
        normalized.remove(0);
    }
    if let Some(home) = home {
        if normalized == "~" {
            return home.to_string_lossy().into_owned();
        }
        if let Some(suffix) = normalized.strip_prefix("~/") {
            return home.join(suffix).to_string_lossy().into_owned();
        }
        #[cfg(windows)]
        if let Some(suffix) = normalized.strip_prefix("~\\") {
            return home.join(suffix).to_string_lossy().into_owned();
        }
    }
    normalized
}

fn home_directory() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

pub(super) fn has_git_ancestor(path: &Path) -> bool {
    let mut current = Some(path);
    while let Some(directory) = current {
        if directory.join(".git").exists() {
            return true;
        }
        current = directory.parent();
    }
    false
}

pub(super) fn normalize_absolute_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() && !path.is_absolute() {
                    normalized.push(component.as_os_str());
                }
            }
        }
    }
    normalized
}
