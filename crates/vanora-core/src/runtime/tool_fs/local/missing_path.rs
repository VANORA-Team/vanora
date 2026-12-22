//! Errors for missing paths that help a model correct its request.
//!
//! Every path named here has passed the checks that decide whether the file
//! tools may read it. An entry that fails one of them counts as absent, so the
//! message neither names it nor differs from the message for a path that does
//! not exist.

use std::{
    ffi::OsStr,
    fmt::Write as _,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
};

use super::{
    super::paths::{PathNotFound, normalize_absolute_path, starts_with_native},
    LocalToolFileSystem, ToolFileSystem, ToolPath, ToolWalkAction,
};
use crate::runtime::{CancellationToken, permissions::is_protected_path};

/// Names read from the deepest existing folder to look for a misspelling.
const MAX_LISTED_NAMES: usize = 1_000;

/// Entries visited to look for the same file below another folder.
const MAX_SEARCHED_ENTRIES: usize = 10_000;

/// More equally good matches than this say nothing about the intended one.
const MAX_CLOSE_MATCHES: usize = 3;

/// Largest number of typing mistakes in a name that still counts as close.
const MAX_NAME_DISTANCE: usize = 3;

impl LocalToolFileSystem {
    /// Describe a path that does not exist: what `input` resolved to, how much
    /// of it does exist, and what the model may have meant.
    pub(super) async fn missing_path_error(
        &self,
        root: &Path,
        input: &str,
        candidate: &Path,
    ) -> anyhow::Error {
        let target = normalize_absolute_path(candidate);
        let mut missing = PathNotFound {
            input: input.to_owned(),
            hints: String::new(),
        };
        let Some((folder, existing)) = self.deepest_readable(root, &target) else {
            // An existing path outside the readable folders is refused as such.
            // Giving a missing one the same answer hides which of them exist.
            if self.host_task_checkout.is_none()
                && !self.read_outside.load(Ordering::Acquire)
                && !starts_with_native(&target, root)
                && self.additional_root(&target).is_none()
            {
                return anyhow::anyhow!("path escapes the working directory: {input}");
            }
            return missing.into();
        };
        let display = |path: &Path| {
            self.display_path(
                &ToolPath::new(root.to_string_lossy()),
                &ToolPath::new(path.to_string_lossy()),
            )
        };

        let resolved = dunce::simplified(&target);
        if resolved != dunce::simplified(Path::new(input)) {
            let _ = write!(missing.hints, "\nResolved to: {}", resolved.display());
        }
        let absent = target
            .strip_prefix(existing)
            .map(|absent| absent.iter().collect::<Vec<_>>())
            .unwrap_or_default();
        let found = display(&folder);
        let _ = if absent.is_empty() {
            // Unix refuses a `..` that follows a missing folder, even when the
            // path exists without that detour.
            write!(missing.hints, "\nClose match: {found}")
        } else if folder.is_dir() {
            write!(missing.hints, "\nDeepest readable folder: {found}")
        } else {
            write!(missing.hints, "\n{found} is a file, not a folder")
        };
        if folder.is_dir() {
            for path in self.close_matches(root, &folder, &absent).await {
                let _ = write!(missing.hints, "\nClose match: {}", display(&path));
            }
        }
        missing.into()
    }

    /// Return the canonical form of `path` when the file tools may read it.
    fn readable(&self, path: &Path, root: &Path) -> Option<PathBuf> {
        self.check_privacy_path(path).ok()?;
        self.denials.check_read(path).ok()?;
        let canonical = path.canonicalize().ok()?;
        self.check_resolved_read(&canonical, root, "").ok()?;
        (!is_protected_path(path) && !is_protected_path(&canonical)).then_some(canonical)
    }

    /// Find the longest readable prefix of `target`, in its canonical form and
    /// as it is spelled in `target`.
    fn deepest_readable<'a>(&self, root: &Path, target: &'a Path) -> Option<(PathBuf, &'a Path)> {
        // Start at the top and stop at the first gap, so that the work depends
        // on the folders that exist and not on the length of the input.
        let prefixes = target.ancestors().collect::<Vec<_>>();
        let existing = prefixes
            .into_iter()
            .rev()
            .take_while(|prefix| prefix.exists())
            .collect::<Vec<_>>();
        existing
            .into_iter()
            .rev()
            .find_map(|prefix| Some((self.readable(prefix, root)?, prefix)))
    }

    /// Suggest at most [`MAX_CLOSE_MATCHES`] readable paths for the components
    /// that `folder` does not contain.
    async fn close_matches(&self, root: &Path, folder: &Path, absent: &[&OsStr]) -> Vec<PathBuf> {
        let Some((name, below)) = absent.split_first() else {
            return Vec::new();
        };
        let similar = self.similar_names(root, folder, name).await;
        // A corrected folder name is only convincing when the rest of the path
        // exists below it.
        let complete = similar
            .iter()
            .map(|path| {
                below
                    .iter()
                    .fold(path.clone(), |path, name| path.join(name))
            })
            .filter(|path| self.readable(path, root).is_some())
            .collect::<Vec<_>>();
        if !complete.is_empty() {
            return complete;
        }
        let moved = self.same_trailing_path(root, folder, absent).await;
        if moved.is_empty() { similar } else { moved }
    }

    /// Find the entries of `folder` whose names are closest to `name`.
    async fn similar_names(&self, root: &Path, folder: &Path, name: &OsStr) -> Vec<PathBuf> {
        let wanted = name.to_string_lossy().to_lowercase();
        let (names, _) = self
            .read_directory_names(
                &ToolPath::new(folder.to_string_lossy()),
                MAX_LISTED_NAMES,
                &CancellationToken::new(),
            )
            .await
            .unwrap_or_default();
        // Drop hidden entries before ranking. One that ranked first would
        // otherwise suppress the others and thereby show that it exists.
        let ranked = names.into_iter().filter_map(|name| {
            let distance = name_distance(&wanted, &name.to_lowercase())?;
            let path = folder.join(name);
            self.readable(&path, root)?;
            Some((distance, path))
        });
        best_matches(ranked, |best, distance| distance < best)
    }

    /// Find entries elsewhere in the workspace that share the most trailing
    /// components with the missing path. This recovers folders that were
    /// dropped from, or guessed at, in the middle of a path.
    async fn same_trailing_path(
        &self,
        root: &Path,
        folder: &Path,
        absent: &[&OsStr],
    ) -> Vec<PathBuf> {
        let (Some(base), Some(file_name)) = (self.search_base(root, folder), absent.last()) else {
            return Vec::new();
        };
        let file_name = file_name.to_string_lossy().into_owned();
        // The walk is the one `find` uses, so it applies the same ignore rules
        // and leaves out the same hidden paths. Links are skipped because their
        // targets may be outside the readable folders.
        let walk = self
            .walk_entries_until(
                &ToolPath::new(base.to_string_lossy()),
                MAX_SEARCHED_ENTRIES,
                Box::new(move |entry| {
                    let name = entry.relative_path.rsplit('/').next();
                    if !entry.is_symlink
                        && name.is_some_and(|name| name.eq_ignore_ascii_case(&file_name))
                    {
                        ToolWalkAction::Include
                    } else {
                        ToolWalkAction::Skip
                    }
                }),
            )
            .await
            .unwrap_or_default();
        let folder = dunce::simplified(folder);
        let wanted = folder
            .strip_prefix(dunce::simplified(&base))
            .unwrap_or(folder)
            .iter()
            .chain(absent.iter().copied())
            .collect::<Vec<_>>();
        let ranked = walk.entries.into_iter().map(|entry| {
            let shared = entry
                .relative_path
                .rsplit('/')
                .zip(wanted.iter().rev())
                .take_while(|(found, wanted)| wanted.eq_ignore_ascii_case(found))
                .count();
            (shared, PathBuf::from(entry.path.as_str()))
        });
        let mut matches = best_matches(ranked, |best, shared| shared > best);
        matches.retain(|path| self.readable(path, root).is_some());
        matches
    }

    /// The workspace folder that contains `folder`. A folder reached through
    /// general outside access has none, because a search there could cover an
    /// entire disk.
    fn search_base(&self, root: &Path, folder: &Path) -> Option<PathBuf> {
        if starts_with_native(folder, root) {
            return Some(root.to_path_buf());
        }
        self.additional_root(folder).or_else(|| {
            self.host_task_checkout
                .clone()
                .filter(|checkout| starts_with_native(folder, checkout))
        })
    }
}

/// Keep the paths that share the best rank, or none when there are too many of
/// them to point at one.
fn best_matches(
    ranked: impl Iterator<Item = (usize, PathBuf)>,
    is_better: impl Fn(usize, usize) -> bool,
) -> Vec<PathBuf> {
    let mut best = None;
    let mut matches = Vec::new();
    for (rank, path) in ranked {
        if best.is_none_or(|best| is_better(best, rank)) {
            best = Some(rank);
            matches.clear();
        }
        if best == Some(rank) {
            matches.push(path);
        }
    }
    if matches.len() > MAX_CLOSE_MATCHES {
        matches.clear();
    }
    matches.sort();
    matches
}

/// Count the insertions, deletions, substitutions, and swaps of neighbouring
/// characters between two names. Return `None` unless at most a quarter of the
/// longer name differs.
fn name_distance(left: &str, right: &str) -> Option<usize> {
    let left = left.chars().collect::<Vec<_>>();
    let right = right.chars().collect::<Vec<_>>();
    let limit = (left.len().max(right.len()) / 4).min(MAX_NAME_DISTANCE);
    // The length difference is a lower bound, and checking it first also keeps
    // the table small when one of the names is very long.
    if left.len().abs_diff(right.len()) > limit {
        return None;
    }
    let mut table = vec![vec![0usize; right.len() + 1]; left.len() + 1];
    for (row, cells) in table.iter_mut().enumerate() {
        cells[0] = row;
    }
    for (column, cell) in table[0].iter_mut().enumerate() {
        *cell = column;
    }
    for row in 1..=left.len() {
        for column in 1..=right.len() {
            let replaced = usize::from(left[row - 1] != right[column - 1]);
            let mut distance = (table[row - 1][column] + 1)
                .min(table[row][column - 1] + 1)
                .min(table[row - 1][column - 1] + replaced);
            if row > 1
                && column > 1
                && left[row - 1] == right[column - 2]
                && left[row - 2] == right[column - 1]
            {
                distance = distance.min(table[row - 2][column - 2] + 1);
            }
            table[row][column] = distance;
        }
    }
    Some(table[left.len()][right.len()]).filter(|distance| *distance <= limit)
}
