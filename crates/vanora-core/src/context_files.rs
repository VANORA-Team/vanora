//! Pi-compatible project instruction discovery for headless sessions.

use std::{
    collections::HashSet,
    env, fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug)]
pub(crate) struct ContextFile {
    pub path: PathBuf,
    pub content: String,
}

const CONTEXT_FILE_NAMES: &[&str] = &[
    "AGENTS.override.md",
    "AGENTS.md",
    "AGENTS.MD",
    "CLAUDE.md",
    "CLAUDE.MD",
];

/// Load the global instruction file followed by the closest applicable file
/// from each directory between the repository/home boundary and the working
/// directory.
pub(crate) fn load_context_files(
    cwd: Option<&Path>,
    agent_dir: &Path,
    checkout: Option<&Path>,
) -> Vec<ContextFile> {
    let home = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    load_context_files_with_boundaries(cwd, agent_dir, checkout, home.as_deref())
}

fn load_context_files_with_boundaries(
    cwd: Option<&Path>,
    agent_dir: &Path,
    checkout: Option<&Path>,
    home: Option<&Path>,
) -> Vec<ContextFile> {
    let mut files = Vec::new();
    let mut seen = HashSet::new();

    if let Some(file) = load_context_file(agent_dir, None) {
        seen.insert(context_file_identity(&file.path));
        files.push(file);
    }

    let Some(cwd) = cwd else {
        return files;
    };
    let canonical_cwd = canonical_or_original(cwd);
    let canonical_checkout = checkout.map(canonical_or_original);
    let canonical_home = home.map(canonical_or_original);
    let canonical_temp = canonical_or_original(&env::temp_dir());

    let mut directories = Vec::new();
    for directory in canonical_cwd.ancestors() {
        if let Some(checkout) = canonical_checkout.as_deref() {
            if !directory.starts_with(checkout) {
                break;
            }
            directories.push(directory.to_path_buf());
            if directory == checkout {
                break;
            }
            continue;
        }
        // Do not walk into a shared system temp directory above a temporary workspace.
        if directory == canonical_temp.as_path() && directory != canonical_cwd.as_path() {
            break;
        }
        directories.push(directory.to_path_buf());
        if directory.join(".git").exists() || canonical_home.as_deref() == Some(directory) {
            break;
        }
    }
    directories.reverse();
    let allowed_root = canonical_checkout.or_else(|| directories.first().cloned());
    for directory in &directories {
        let Some(file) = load_context_file(directory, allowed_root.as_deref()) else {
            continue;
        };
        if seen.insert(context_file_identity(&file.path)) {
            files.push(file);
        }
    }

    files
}

fn load_context_file(directory: &Path, allowed_root: Option<&Path>) -> Option<ContextFile> {
    for name in CONTEXT_FILE_NAMES {
        let mut path = directory.join(name);
        match fs::symlink_metadata(&path) {
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => {
                log::warn!(
                    "vanora: could not inspect context file {}: {error}",
                    path.display()
                );
                continue;
            }
        }
        if let Some(allowed_root) = allowed_root {
            // Reject symlinks that resolve outside the allowed directory chain.
            path = match path.canonicalize() {
                Ok(target) if target.starts_with(allowed_root) => target,
                _ => continue,
            };
        }
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => {
                log::warn!(
                    "vanora: could not inspect context file {}: {error}",
                    path.display()
                );
                continue;
            }
        };
        if !metadata.is_file() {
            continue;
        }

        match fs::read_to_string(&path) {
            Ok(content) => {
                return Some(ContextFile {
                    path: canonical_or_original(&path),
                    content: content
                        .strip_prefix('\u{feff}')
                        .unwrap_or(&content)
                        .to_owned(),
                });
            }
            Err(error) => {
                log::warn!(
                    "vanora: could not read context file {}: {error}",
                    path.display()
                );
            }
        }
    }
    None
}

fn context_file_identity(path: &Path) -> PathBuf {
    canonical_or_original(path)
}

fn canonical_or_original(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upward_traversal_stops_at_git_root_and_home_boundary() {
        let temp = tempfile::tempdir().unwrap();
        let outer = temp.path().join("outer");
        let repo = outer.join("repo");
        let nested = repo.join("sub/deep");
        let agent_dir = temp.path().join("agent");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(outer.join("AGENTS.md"), "outer secret").unwrap();
        fs::write(repo.join("AGENTS.md"), "repo instructions").unwrap();
        fs::write(nested.join("AGENTS.md"), "nested instructions").unwrap();

        let files = load_context_files_with_boundaries(Some(&nested), &agent_dir, None, None);
        let contents: Vec<&str> = files.iter().map(|file| file.content.as_str()).collect();
        assert_eq!(contents, vec!["repo instructions", "nested instructions"]);

        // Without a .git directory, traversal stops at the home directory boundary.
        let root_parent = temp.path().join("above-home");
        let fake_home = root_parent.join("home");
        let work = fake_home.join("work");
        fs::create_dir_all(&work).unwrap();
        fs::write(root_parent.join("AGENTS.md"), "above home").unwrap();
        fs::write(fake_home.join("AGENTS.md"), "home instructions").unwrap();
        fs::write(work.join("AGENTS.md"), "work instructions").unwrap();

        let files =
            load_context_files_with_boundaries(Some(&work), &agent_dir, None, Some(&fake_home));
        let contents: Vec<&str> = files.iter().map(|file| file.content.as_str()).collect();
        assert_eq!(contents, vec!["home instructions", "work instructions"]);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_agents_md_outside_directory_chain_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let outside = temp.path().join("secret.txt");
        let repo = temp.path().join("repo");
        let nested = repo.join("nested");
        let agent_dir = temp.path().join("agent");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(&outside, "secret outside repo").unwrap();
        fs::write(repo.join("AGENTS.md"), "repo instructions").unwrap();
        std::os::unix::fs::symlink(&outside, nested.join("AGENTS.md")).unwrap();

        let files = load_context_files_with_boundaries(Some(&nested), &agent_dir, None, None);
        let contents: Vec<&str> = files.iter().map(|file| file.content.as_str()).collect();
        assert_eq!(contents, vec!["repo instructions"]);
    }
}
