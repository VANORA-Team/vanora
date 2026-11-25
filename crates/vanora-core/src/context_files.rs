//! Pi-compatible project instruction discovery for headless sessions.

use std::{
    collections::HashSet,
    fs,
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
/// from each directory between the filesystem root and the working directory.
pub(crate) fn load_context_files(
    cwd: Option<&Path>,
    agent_dir: &Path,
    checkout: Option<&Path>,
) -> Vec<ContextFile> {
    let mut files = Vec::new();
    let mut seen = HashSet::new();

    if let Some(file) = load_context_file(agent_dir, None) {
        seen.insert(context_file_identity(&file.path));
        files.push(file);
    }

    let mut directories = cwd
        .into_iter()
        .flat_map(Path::ancestors)
        .take_while(|directory| checkout.is_none_or(|checkout| directory.starts_with(checkout)))
        .collect::<Vec<_>>();
    directories.reverse();
    for directory in directories {
        let Some(file) = load_context_file(directory, checkout) else {
            continue;
        };
        if seen.insert(context_file_identity(&file.path)) {
            files.push(file);
        }
    }

    files
}

fn load_context_file(directory: &Path, checkout: Option<&Path>) -> Option<ContextFile> {
    for name in CONTEXT_FILE_NAMES {
        let mut path = directory.join(name);
        if let Some(checkout) = checkout {
            // An instruction file in the transferred tree can be a symlink.
            path = match path.canonicalize() {
                Ok(target) if target.starts_with(checkout) => target,
                _ => continue,
            };
        }
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => {
                eprintln!(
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
                eprintln!(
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
