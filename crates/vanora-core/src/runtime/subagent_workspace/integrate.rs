//! Three-way merge of a subagent's changes into the parent's current files.
//!
//! The subagent started from a snapshot that includes the parent's uncommitted
//! changes, and the parent may have worked on since. Merging the branch with
//! Git would therefore refuse, or commit the parent's own work. This compares
//! three versions of each changed file instead: the snapshot, the subagent's
//! and the one in the parent's working tree. It only plans. The tool that asked
//! for the plan writes the files, under the session's permissions.

use super::*;
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// Labels of the two sides in conflict markers.
const PARENT_LABEL: &str = "parent workspace";
const SUBAGENT_LABEL: &str = "subagent";

const SYMLINK_MODE: &str = "120000";
const GITLINK_MODE: &str = "160000";
const EXECUTABLE_MODE: &str = "100755";
const ABSENT_MODE: &str = "000000";

#[derive(Debug)]
pub(crate) struct Plan {
    pub(crate) files: Vec<PlannedFile>,
}

#[derive(Debug)]
pub(crate) struct PlannedFile {
    /// The path below the repository root, with `/` between its parts.
    pub(crate) path: String,
    /// What the parent's file contained when the plan was made.
    pub(crate) current: Option<Vec<u8>>,
    pub(crate) outcome: Outcome,
    /// Set when the subagent changed whether the file can be executed.
    pub(crate) executable: Option<bool>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The parent's file has the change already.
    Applied,
    Write(Vec<u8>),
    Delete,
    Conflict {
        reason: &'static str,
        /// The file with conflict markers, or the subagent's version of a file
        /// the parent deleted.
        merged: Option<Vec<u8>>,
    },
}

impl Plan {
    pub(crate) fn is_applied(&self) -> bool {
        self.files
            .iter()
            .all(|file| file.outcome == Outcome::Applied)
    }

    pub(crate) fn conflicts(&self) -> impl Iterator<Item = &PlannedFile> {
        self.files
            .iter()
            .filter(|file| matches!(file.outcome, Outcome::Conflict { .. }))
    }

    /// Name up to `limit` files and say whether they merge.
    pub(crate) fn summary(&self, limit: usize) -> String {
        let listed = |files: Vec<&PlannedFile>| {
            let mut names = files
                .iter()
                .take(limit)
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            if files.len() > limit {
                names.push_str(&format!(" and {} more", files.len() - limit));
            }
            names
        };
        let conflicts = self.conflicts().collect::<Vec<_>>();
        let fits = if conflicts.is_empty() {
            "It merges into the current files without conflicts.".to_owned()
        } else {
            format!("Conflicts with the current files: {}.", listed(conflicts))
        };
        format!(
            "{} file(s): {}. {fits}",
            self.files.len(),
            listed(self.files.iter().collect())
        )
    }
}

/// One file that differs between the snapshot and the subagent's commit.
struct Change {
    path: String,
    old_mode: String,
    new_mode: String,
    old_blob: String,
    new_blob: String,
}

/// Compare the subagent's changes from `base` to `tip` with the files in
/// `repo_root`. With `only`, the plan leaves the other files out.
pub(crate) fn plan(
    repo_root: &Path,
    base: &str,
    tip: &str,
    only: Option<&[String]>,
) -> Result<Plan> {
    let mut changes = changed_files(repo_root, base, tip)?;
    if let Some(only) = only {
        for path in only {
            anyhow::ensure!(
                changes.iter().any(|change| &change.path == path),
                "the subagent did not change {path:?}"
            );
        }
        changes.retain(|change| only.contains(&change.path));
    }
    let blobs = read_blobs(
        repo_root,
        changes
            .iter()
            .flat_map(|change| {
                [
                    (&change.old_mode, &change.old_blob),
                    (&change.new_mode, &change.new_blob),
                ]
            })
            .filter(|(mode, _)| *mode != ABSENT_MODE && *mode != GITLINK_MODE)
            .map(|(_, blob)| blob.as_str())
            .collect(),
    )?;
    let filtered = filtered_paths(repo_root, &changes)?;
    let scratch = tempfile::Builder::new()
        .prefix("vanora-integrate-")
        .tempdir()
        .context("create a directory for merging files")?;
    let files = changes
        .into_iter()
        .map(|change| plan_file(repo_root, change, &blobs, &filtered, scratch.path()))
        .collect::<Result<Vec<_>>>()?;
    Ok(Plan { files })
}

fn plan_file(
    repo_root: &Path,
    change: Change,
    blobs: &BTreeMap<String, Vec<u8>>,
    filtered: &HashSet<String>,
    scratch: &Path,
) -> Result<PlannedFile> {
    let location = change
        .path
        .split('/')
        .fold(repo_root.to_path_buf(), |path, part| path.join(part));
    let conflict = |reason| PlannedFile {
        path: change.path.clone(),
        current: None,
        outcome: Outcome::Conflict {
            reason,
            merged: None,
        },
        executable: None,
    };
    if change.old_mode == GITLINK_MODE || change.new_mode == GITLINK_MODE {
        return Ok(conflict(
            "it is a Git submodule, which has to be updated by hand",
        ));
    }
    let content = |mode: &str, blob: &str| -> Result<Option<Vec<u8>>> {
        if mode == ABSENT_MODE {
            return Ok(None);
        }
        if filtered.contains(&change.path) {
            // The blob is not what a checkout writes, such as an LFS pointer.
            return checked_out(repo_root, &change.path, blob).map(Some);
        }
        blobs
            .get(blob)
            .cloned()
            .map(Some)
            .with_context(|| format!("Git no longer has {blob} for {}", change.path))
    };
    let base = content(&change.old_mode, &change.old_blob)?;
    let theirs = content(&change.new_mode, &change.new_blob)?;
    let metadata = match fs::symlink_metadata(&location) {
        Ok(metadata) => Some(metadata),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            None
        }
        Err(error) => {
            return Err(error).with_context(|| format!("inspect {}", location.display()));
        }
    };
    // Without symbolic links, Git checks one out as a file with its target.
    let link = metadata
        .as_ref()
        .map_or(change.new_mode == SYMLINK_MODE, fs::Metadata::is_symlink);
    if link {
        let target = metadata
            .as_ref()
            .and_then(|_| fs::read_link(&location).ok())
            .map(|target| target.to_string_lossy().replace('\\', "/").into_bytes());
        if target == theirs {
            return Ok(PlannedFile {
                outcome: Outcome::Applied,
                ..conflict("")
            });
        }
        return Ok(conflict(
            "it is a symbolic link, which has to be changed by hand",
        ));
    }
    if metadata.as_ref().is_some_and(fs::Metadata::is_dir) {
        return Ok(conflict("the parent has a directory with this name"));
    }
    let current = metadata
        .is_some()
        .then(|| fs::read(&location))
        .transpose()
        .with_context(|| format!("read {}", location.display()))?;

    let executable = (change.new_mode != ABSENT_MODE
        && (change.old_mode == EXECUTABLE_MODE) != (change.new_mode == EXECUTABLE_MODE))
        .then_some(change.new_mode == EXECUTABLE_MODE);
    let mut outcome = merge_file(&current, &base, &theirs, scratch)?;
    match &mut outcome {
        // Git writes a new file with the line endings of this checkout.
        Outcome::Write(contents) if current.is_none() => {
            *contents = checked_out(repo_root, &change.path, &change.new_blob)?;
        }
        Outcome::Applied
            if executable.is_some_and(|wanted| !has_executable(metadata.as_ref(), wanted)) =>
        {
            outcome = Outcome::Write(current.clone().unwrap_or_default());
        }
        _ => {}
    }
    Ok(PlannedFile {
        path: change.path,
        current,
        outcome,
        executable,
    })
}

/// Whether the file's executable bit already is as `wanted`.
#[cfg(unix)]
fn has_executable(metadata: Option<&fs::Metadata>, wanted: bool) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.is_none_or(|metadata| (metadata.permissions().mode() & 0o100 != 0) == wanted)
}

#[cfg(not(unix))]
fn has_executable(_metadata: Option<&fs::Metadata>, _wanted: bool) -> bool {
    true
}

fn merge_file(
    current: &Option<Vec<u8>>,
    base: &Option<Vec<u8>>,
    theirs: &Option<Vec<u8>>,
    scratch: &Path,
) -> Result<Outcome> {
    // Blobs usually have LF line endings where the working tree has CRLF.
    let text = [current, base, theirs]
        .into_iter()
        .flatten()
        .all(|contents| !contents.contains(&0));
    let comparable = |contents: &Option<Vec<u8>>| {
        contents.as_ref().map(|contents| {
            if text {
                to_lf(contents)
            } else {
                contents.clone()
            }
        })
    };
    let (ours, base, theirs) = (comparable(current), comparable(base), comparable(theirs));
    let crlf = text && current.as_deref().is_some_and(uses_crlf);
    let render = |contents: Vec<u8>| if crlf { to_crlf(&contents) } else { contents };
    if ours == theirs {
        return Ok(Outcome::Applied);
    }
    if ours == base {
        return Ok(theirs.map_or(Outcome::Delete, |theirs| Outcome::Write(render(theirs))));
    }
    Ok(match (ours, theirs) {
        (Some(ours), Some(theirs)) if text => {
            let (merged, clean) = merge_text(&ours, &base.unwrap_or_default(), &theirs, scratch)?;
            if clean && merged == ours {
                // The parent has the change, and worked on the file since.
                Outcome::Applied
            } else if clean {
                Outcome::Write(render(merged))
            } else {
                Outcome::Conflict {
                    reason: "both changed the same lines",
                    merged: Some(render(merged)),
                }
            }
        }
        (Some(_), Some(_)) => Outcome::Conflict {
            reason: "both changed this binary file",
            merged: None,
        },
        (Some(_), None) => Outcome::Conflict {
            reason: "the subagent deleted it and the parent changed it",
            merged: None,
        },
        (None, theirs) => Outcome::Conflict {
            reason: "the parent deleted it and the subagent changed it",
            merged: theirs,
        },
    })
}

/// Merge three versions of a text, and say whether they merged cleanly.
fn merge_text(ours: &[u8], base: &[u8], theirs: &[u8], scratch: &Path) -> Result<(Vec<u8>, bool)> {
    for (name, contents) in [("ours", ours), ("base", base), ("theirs", theirs)] {
        fs::write(scratch.join(name), contents).context("prepare a file for merging")?;
    }
    let output = Command::new("git")
        .current_dir(scratch)
        .args(["merge-file", "-p", "-L", PARENT_LABEL, "-L"])
        .args(["starting snapshot", "-L", SUBAGENT_LABEL])
        .args(["ours", "base", "theirs"])
        .output()
        .context("run git merge-file")?;
    // The exit status is the number of conflicts, at most 127.
    match output.status.code() {
        Some(0) => Ok((output.stdout, true)),
        Some(1..=127) => Ok((output.stdout, false)),
        _ => bail!(
            "git merge-file failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

/// Whether the file at `path` still has a marker that integrating wrote.
pub(crate) fn has_conflict_marker(path: &Path) -> bool {
    fs::read(path).is_ok_and(|contents| {
        contents.split(|byte| *byte == b'\n').any(|line| {
            line.strip_prefix(b"<<<<<<< ")
                .is_some_and(|label| label.starts_with(PARENT_LABEL.as_bytes()))
                || line
                    .strip_prefix(b">>>>>>> ")
                    .is_some_and(|label| label.starts_with(SUBAGENT_LABEL.as_bytes()))
        })
    })
}

fn changed_files(repo_root: &Path, base: &str, tip: &str) -> Result<Vec<Change>> {
    let output = git_output(
        repo_root,
        ["diff-tree", "-r", "-z", "--raw", "--no-renames", base, tip],
    )
    .context("list the files the subagent changed")?;
    let mut fields = output.split(|byte| *byte == 0);
    let mut changes = Vec::new();
    while let Some(field) = fields.next().filter(|field| !field.is_empty()) {
        // `:<old mode> <new mode> <old blob> <new blob> <status>`, then the path.
        let field = String::from_utf8_lossy(field);
        let parts = field.trim_start_matches(':').split(' ').collect::<Vec<_>>();
        let [old_mode, new_mode, old_blob, new_blob, _status] = parts[..] else {
            bail!("Git described a change in an unknown format: {field}");
        };
        let path = fields
            .next()
            .context("Git described a change without a path")?;
        changes.push(Change {
            path: String::from_utf8(path.to_vec())
                .context("file names that are not UTF-8 cannot be integrated")?,
            old_mode: old_mode.to_owned(),
            new_mode: new_mode.to_owned(),
            old_blob: old_blob.to_owned(),
            new_blob: new_blob.to_owned(),
        });
    }
    Ok(changes)
}

/// Read `blobs` with one Git process.
fn read_blobs(repo_root: &Path, blobs: BTreeSet<&str>) -> Result<BTreeMap<String, Vec<u8>>> {
    if blobs.is_empty() {
        return Ok(BTreeMap::new());
    }
    let request = blobs.iter().fold(String::new(), |mut request, blob| {
        request.push_str(blob);
        request.push('\n');
        request
    });
    let output = git_with_input(repo_root, &["cat-file", "--batch"], request.into_bytes())?;
    let mut contents = BTreeMap::new();
    let mut rest = output.as_slice();
    while !rest.is_empty() {
        let end = rest
            .iter()
            .position(|byte| *byte == b'\n')
            .context("Git ended an object without its header")?;
        let header = String::from_utf8_lossy(&rest[..end]).into_owned();
        rest = &rest[end + 1..];
        let mut parts = header.split(' ');
        let (Some(name), Some("blob"), Some(size)) = (parts.next(), parts.next(), parts.next())
        else {
            // The caller names the file of a blob that is missing here.
            continue;
        };
        let size = size.parse::<usize>().context("Git sent an invalid size")?;
        let blob = rest.get(..size).context("Git ended an object early")?;
        contents.insert(name.to_owned(), blob.to_vec());
        rest = rest.get(size + 1..).unwrap_or_default();
    }
    Ok(contents)
}

/// The changed files that Git converts, beyond their line endings, between a
/// blob and the working tree.
fn filtered_paths(repo_root: &Path, changes: &[Change]) -> Result<HashSet<String>> {
    if changes.is_empty() {
        return Ok(HashSet::new());
    }
    let request = changes.iter().fold(Vec::new(), |mut request, change| {
        request.extend_from_slice(change.path.as_bytes());
        request.push(0);
        request
    });
    let output = git_with_input(
        repo_root,
        &[
            "check-attr",
            "-z",
            "--stdin",
            "filter",
            "ident",
            "working-tree-encoding",
        ],
        request,
    )?;
    let fields = output.split(|byte| *byte == 0).collect::<Vec<_>>();
    let (attributes, _) = fields.as_chunks::<3>();
    Ok(attributes
        .iter()
        .filter(|[_, _, value]| !matches!(*value, b"unspecified" | b"unset"))
        .map(|[path, _, _]| String::from_utf8_lossy(path).into_owned())
        .collect())
}

/// `blob` as Git writes it to the working tree at `path`.
fn checked_out(repo_root: &Path, path: &str, blob: &str) -> Result<Vec<u8>> {
    git_output(
        repo_root,
        ["cat-file", "--filters", &format!("--path={path}"), blob],
    )
    .with_context(|| format!("read the subagent's version of {path}"))
}

fn git_with_input(repo_root: &Path, args: &[&str], input: Vec<u8>) -> Result<Vec<u8>> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("run Git in {}", repo_root.display()))?;
    let mut stdin = child.stdin.take().context("Git has no input pipe")?;
    // Git answers while it still reads, so both sides have to move.
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let output = child
        .wait_with_output()
        .with_context(|| format!("run Git in {}", repo_root.display()))?;
    let written = writer.join();
    if !output.status.success() {
        bail!(
            "Git command failed in {}: {}",
            repo_root.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    match written {
        Ok(written) => written.context("send Git its input")?,
        Err(_) => bail!("sending Git its input failed"),
    }
    Ok(output.stdout)
}

fn to_lf(contents: &[u8]) -> Vec<u8> {
    let mut converted = Vec::with_capacity(contents.len());
    for (index, byte) in contents.iter().enumerate() {
        if *byte != b'\r' || contents.get(index + 1) != Some(&b'\n') {
            converted.push(*byte);
        }
    }
    converted
}

fn to_crlf(contents: &[u8]) -> Vec<u8> {
    let mut converted = Vec::with_capacity(contents.len() + contents.len() / 16);
    for byte in contents {
        if *byte == b'\n' {
            converted.push(b'\r');
        }
        converted.push(*byte);
    }
    converted
}

/// Whether most lines of a text end with CRLF.
fn uses_crlf(contents: &[u8]) -> bool {
    let lines = contents.iter().filter(|byte| **byte == b'\n').count();
    let crlf = contents.windows(2).filter(|pair| *pair == b"\r\n").count();
    crlf * 2 > lines
}
