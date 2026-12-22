//! Hints for missing paths that help a model correct its request.
//!
//! Every path named here has passed the checks of the file tools and the
//! session's own rules for `read`. An entry that fails one of them counts as
//! absent from the start, so the hints neither name it nor differ from those
//! for a workspace without it.

use std::{
    ffi::OsStr,
    fmt::Write as _,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
};

use super::{
    super::paths::starts_with_native, LocalToolFileSystem, ToolFileSystem, ToolPath, ToolWalkAction,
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

/// The part of the filesystem around a missing path that may be described.
pub(super) struct Surroundings<'a> {
    pub(super) files: &'a LocalToolFileSystem,
    pub(super) root: &'a Path,
    /// Whether the session's rules let `read` open a path spelled this way.
    pub(super) may_read: &'a (dyn Fn(&str) -> bool + Send + Sync),
}

impl Surroundings<'_> {
    /// Describe a path that does not exist: what `input` resolved to, how much
    /// of it does exist, and what the model may have meant. Each line starts
    /// with a line break.
    pub(super) async fn describe(&self, input: &str, target: &Path) -> String {
        let mut hints = String::new();
        let resolved = dunce::simplified(target);
        if resolved != dunce::simplified(Path::new(input)) {
            let _ = write!(hints, "\nResolved to: {}", resolved.display());
        }
        let Some((folder, existing)) = self.deepest_readable(target) else {
            return hints;
        };
        let absent = target
            .strip_prefix(existing)
            .map(|absent| absent.iter().collect::<Vec<_>>())
            .unwrap_or_default();
        let found = self.display(&folder);
        let _ = if absent.is_empty() {
            // Unix refuses a `..` that follows a missing folder, even when the
            // path exists without that detour.
            write!(hints, "\nClose match: {found}")
        } else if folder.is_dir() {
            write!(hints, "\nDeepest readable folder: {found}")
        } else {
            write!(hints, "\n{found} is a file, not a folder")
        };
        if folder.is_dir() {
            for path in self.close_matches(&folder, &absent).await {
                let _ = write!(hints, "\nClose match: {}", self.display(&path));
            }
        }
        hints
    }

    /// Whether `target` lies outside every folder the file tools may read.
    pub(super) fn exclude(&self, target: &Path) -> bool {
        self.files.host_task_checkout.is_none()
            && !self.files.read_outside.load(Ordering::Acquire)
            && !starts_with_native(target, self.root)
            && self.files.additional_root(target).is_none()
            // Another spelling of a readable folder, such as a different case
            // on Windows, only shows in the canonical form of its prefixes.
            && self.deepest_readable(target).is_none()
    }

    fn display(&self, path: &Path) -> String {
        self.files.display_path(
            &ToolPath::new(self.root.to_string_lossy()),
            &ToolPath::new(path.to_string_lossy()),
        )
    }

    /// Return the canonical form of `path` when the file tools may read it.
    fn readable(&self, path: &Path) -> Option<PathBuf> {
        self.files.check_privacy_path(path).ok()?;
        self.files.denials.check_read(path).ok()?;
        let canonical = path.canonicalize().ok()?;
        self.files
            .check_resolved_read(&canonical, self.root, "")
            .ok()?;
        (!is_protected_path(path) && !is_protected_path(&canonical)).then_some(canonical)
    }

    /// Whether a `read` of `path` would be allowed and find something.
    fn suggestible(&self, path: &Path) -> bool {
        (self.may_read)(&self.display(path)) && self.readable(path).is_some()
    }

    /// Find the longest readable prefix of `target`, in its canonical form and
    /// as it is spelled in `target`.
    fn deepest_readable<'t>(&self, target: &'t Path) -> Option<(PathBuf, &'t Path)> {
        // Start at the top and stop at the first gap, so that the work depends
        // on the folders that exist and not on the length of the input.
        let prefixes = target.ancestors().collect::<Vec<_>>();
        let existing = prefixes
            .into_iter()
            .rev()
            .take_while(|prefix| prefix.exists())
            .collect::<Vec<_>>();
        existing.into_iter().rev().find_map(|prefix| {
            let canonical = self.readable(prefix)?;
            (self.may_read)(&self.display(&canonical)).then_some((canonical, prefix))
        })
    }

    /// Suggest at most [`MAX_CLOSE_MATCHES`] paths for the components that
    /// `folder` does not contain.
    async fn close_matches(&self, folder: &Path, absent: &[&OsStr]) -> Vec<PathBuf> {
        let Some((name, below)) = absent.split_first() else {
            return Vec::new();
        };
        let similar = self.similar_names(folder, name).await;
        // A corrected folder name is only convincing when the rest of the path
        // exists below it.
        let complete = similar
            .iter()
            .map(|path| {
                below
                    .iter()
                    .fold(path.clone(), |path, name| path.join(name))
            })
            .filter(|path| self.suggestible(path))
            .collect::<Vec<_>>();
        if !complete.is_empty() {
            return complete;
        }
        let moved = self.same_trailing_path(folder, absent).await;
        if moved.is_empty() { similar } else { moved }
    }

    /// Find the entries of `folder` whose names are closest to `name`.
    async fn similar_names(&self, folder: &Path, name: &OsStr) -> Vec<PathBuf> {
        let wanted = name.to_string_lossy().to_lowercase();
        let (names, _) = self
            .files
            .read_directory_names(
                &ToolPath::new(folder.to_string_lossy()),
                MAX_LISTED_NAMES,
                &CancellationToken::new(),
            )
            .await
            .unwrap_or_default();
        let ranked = names
            .into_iter()
            .filter_map(|name| {
                let distance = name_distance(&wanted, &name.to_lowercase())?;
                Some((distance, folder.join(name)))
            })
            .collect();
        self.best_matches(ranked)
    }

    /// Find entries elsewhere in the workspace that share the most trailing
    /// components with the missing path. This recovers folders that were
    /// dropped from, or guessed at, in the middle of a path.
    async fn same_trailing_path(&self, folder: &Path, absent: &[&OsStr]) -> Vec<PathBuf> {
        let (Some(base), Some(file_name)) = (self.search_base(folder), absent.last()) else {
            return Vec::new();
        };
        let file_name = file_name.to_string_lossy().into_owned();
        // The walk is the one `find` uses, so it applies the same ignore rules
        // and leaves out the same hidden paths. Links are skipped because their
        // targets may be outside the readable folders.
        let walk = self
            .files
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
        let ranked = walk
            .entries
            .into_iter()
            .map(|entry| {
                let shared = entry
                    .relative_path
                    .rsplit('/')
                    .zip(wanted.iter().rev())
                    .take_while(|(found, wanted)| wanted.eq_ignore_ascii_case(found))
                    .count();
                (wanted.len() - shared, PathBuf::from(entry.path.as_str()))
            })
            .collect();
        self.best_matches(ranked)
    }

    /// The workspace folder that contains `folder`. A folder reached through
    /// general outside access has none, because a search there could cover an
    /// entire disk.
    fn search_base(&self, folder: &Path) -> Option<PathBuf> {
        if starts_with_native(folder, self.root) {
            return Some(self.root.to_path_buf());
        }
        self.files.additional_root(folder).or_else(|| {
            self.files
                .host_task_checkout
                .clone()
                .filter(|checkout| starts_with_native(folder, checkout))
        })
    }

    /// Keep the paths with the lowest rank, or none when there are too many of
    /// them to point at one.
    ///
    /// A path that may not be named is dropped before it can take a rank or
    /// count towards the limit. It would otherwise show that it exists by
    /// displacing the paths that may be named.
    fn best_matches(&self, mut ranked: Vec<(usize, PathBuf)>) -> Vec<PathBuf> {
        ranked.sort();
        let mut best = ranked
            .chunk_by(|left, right| left.0 == right.0)
            .map(|equal| {
                equal
                    .iter()
                    .map(|(_, path)| path)
                    .filter(|path| self.suggestible(path))
                    .take(MAX_CLOSE_MATCHES + 1)
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .find(|matches| !matches.is_empty())
            .unwrap_or_default();
        if best.len() > MAX_CLOSE_MATCHES {
            best.clear();
        }
        best
    }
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
