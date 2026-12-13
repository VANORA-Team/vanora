//! The Codex-compatible `apply_patch` patch format.
//!
//! Codex models are trained on one free-form patch language, so the parser here
//! accepts exactly that text and nothing else:
//!
//! ```text
//! *** Begin Patch
//! *** Add File: src/config.rs
//! +pub const TIMEOUT: u64 = 60;
//! *** Update File: src/main.rs
//! @@ fn main
//! -    let timeout = 30;
//! +    let timeout = 60;
//! *** Update File: src/old.rs
//! *** Move to: src/new.rs
//! @@
//! -old
//! +new
//! *** Delete File: src/obsolete.rs
//! *** End Patch
//! ```
//!
//! Parsing and text transformation live here and never touch the filesystem;
//! [`crate::runtime::tools`] resolves paths, grants permissions, and performs
//! the writes. Keeping the two apart lets authorization inspect the complete
//! patch before anything is created, rewritten, moved, or removed.

mod apply;
#[cfg(test)]
mod tests;

use anyhow::{Context, Result, bail};

pub(crate) use apply::{add_file_content, apply_update_chunks};

/// The Lark definition OpenAI grammar constrained sampling uses.
///
/// It is the shape the Codex models were trained on: a `start` rule that opens
/// with `*** Begin Patch`, lists hunks, and closes with `*** End Patch`. A model
/// that supports grammar tools emits the patch text directly; every other model
/// sends the same text as a `{"input": ...}` function argument.
pub(crate) const OPENAI_LARK_GRAMMAR: &str = r#"start: begin_patch hunk+ end_patch
begin_patch: "*** Begin Patch" LF
end_patch: "*** End Patch" LF?

hunk: add_hunk | delete_hunk | update_hunk
add_hunk: "*** Add File: " filename LF add_line+
delete_hunk: "*** Delete File: " filename LF
update_hunk: "*** Update File: " filename LF change_move? change?

filename: /(.+)/
add_line: "+" /(.*)/ LF -> line

change_move: "*** Move to: " filename LF
change: (change_context | change_line)+ eof_line?
change_context: ("@@" | "@@ " /(.+)/) LF
change_line: ("+" | "-" | " ") /(.*)/ LF
eof_line: "*** End of File" LF

%import common.LF
"#;

const BEGIN_PATCH_MARKER: &str = "*** Begin Patch";
const END_PATCH_MARKER: &str = "*** End Patch";
const ADD_FILE_MARKER: &str = "*** Add File: ";
const DELETE_FILE_MARKER: &str = "*** Delete File: ";
const UPDATE_FILE_MARKER: &str = "*** Update File: ";
const MOVE_TO_MARKER: &str = "*** Move to: ";
const END_OF_FILE_MARKER: &str = "*** End of File";
const CHANGE_CONTEXT_MARKER: &str = "@@";

/// One complete patch: an ordered list of file operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Patch {
    pub(crate) operations: Vec<PatchOperation>,
}

/// A single file operation from a patch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PatchOperation {
    Add(AddFile),
    Delete(DeleteFile),
    Update(UpdateFile),
}

impl PatchOperation {
    /// The path this operation names as its subject.
    pub(crate) fn path(&self) -> &str {
        match self {
            Self::Add(file) => &file.path,
            Self::Delete(file) => &file.path,
            Self::Update(file) => &file.path,
        }
    }

    /// The path this operation moves its subject to, when it moves one.
    pub(crate) fn move_to(&self) -> Option<&str> {
        match self {
            Self::Update(file) => file.move_to.as_deref(),
            Self::Add(_) | Self::Delete(_) => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AddFile {
    pub(crate) path: String,
    pub(crate) lines: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DeleteFile {
    pub(crate) path: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct UpdateFile {
    pub(crate) path: String,
    pub(crate) move_to: Option<String>,
    pub(crate) chunks: Vec<UpdateChunk>,
}

/// One `@@`-delimited hunk of an update.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct UpdateChunk {
    /// The text after `@@`, used to locate the hunk. A bare `@@` leaves it empty.
    pub(crate) context: Option<String>,
    pub(crate) lines: Vec<ChangeLine>,
    /// `*** End of File` requires this hunk to match the end of the file.
    pub(crate) end_of_file: bool,
    /// 1-based patch line of the header, quoted in matching errors.
    pub(crate) patch_line: usize,
}

impl UpdateChunk {
    /// Lines this hunk expects to find, in order.
    pub(crate) fn old_lines(&self) -> Vec<&str> {
        self.lines
            .iter()
            .filter_map(|line| match line {
                ChangeLine::Context(text) | ChangeLine::Remove(text) => Some(text.as_str()),
                ChangeLine::Add(_) => None,
            })
            .collect()
    }

    /// Lines this hunk leaves in place of [`Self::old_lines`].
    pub(crate) fn new_lines(&self) -> Vec<&str> {
        self.lines
            .iter()
            .filter_map(|line| match line {
                ChangeLine::Context(text) | ChangeLine::Add(text) => Some(text.as_str()),
                ChangeLine::Remove(_) => None,
            })
            .collect()
    }

    fn changes_content(&self) -> bool {
        self.lines
            .iter()
            .any(|line| matches!(line, ChangeLine::Add(_) | ChangeLine::Remove(_)))
    }

    fn first_present_line(&self) -> Option<&str> {
        self.lines.iter().find_map(|line| match line {
            ChangeLine::Context(text) | ChangeLine::Add(text) => Some(text.as_str()),
            ChangeLine::Remove(_) => None,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ChangeLine {
    Context(String),
    Remove(String),
    Add(String),
}

impl Patch {
    /// Every path the patch can affect, sources before move targets.
    ///
    /// This is what authorization checks and what the tool locks, so it must
    /// name each path the operation later resolves. Order is the patch order
    /// with move targets immediately after their source.
    pub(crate) fn affected_paths(&self) -> Vec<&str> {
        let mut paths = Vec::new();
        for operation in &self.operations {
            paths.push(operation.path());
            if let Some(target) = operation.move_to() {
                paths.push(target);
            }
        }
        paths
    }
}

/// Read only the paths a patch affects, for authorization before any file access.
///
/// Failing here is better than prompting for a patch that cannot run: the tool
/// rejects the same text later, and the model gets the parse error either way.
pub(crate) fn affected_paths(patch_input: &str) -> Result<Vec<String>> {
    Ok(parse_patch(patch_input)?
        .affected_paths()
        .into_iter()
        .map(str::to_owned)
        .collect())
}

/// Parse a complete patch.
pub(crate) fn parse_patch(input: &str) -> Result<Patch> {
    let lines = patch_lines(input);
    let Some(first) = lines.first().map(String::as_str) else {
        bail!("The first line of the patch must be '{BEGIN_PATCH_MARKER}'.");
    };
    if first != BEGIN_PATCH_MARKER {
        bail!("The first line of the patch must be '{BEGIN_PATCH_MARKER}', found {first:?}.");
    }
    if lines.last().map(String::as_str) != Some(END_PATCH_MARKER) {
        bail!("The last line of the patch must be '{END_PATCH_MARKER}'.");
    }
    // Both markers are consumed by the loop below, which stops at the last line.
    let end = lines.len() - 1;
    let mut index = 1;
    let mut operations = Vec::new();
    while index < end {
        let line = lines[index].clone();
        let header = line.as_str();
        if header.is_empty() {
            bail!(
                "Unexpected blank line at patch line {}. Blank lines are not part of the patch format.",
                index + 1
            );
        }
        let operation = if let Some(path) = marker_argument(header, ADD_FILE_MARKER) {
            index = parse_add_file(&lines, end, index, path, &mut operations)?;
            continue;
        } else if let Some(path) = marker_argument(header, DELETE_FILE_MARKER) {
            let path = require_patch_path(path, "*** Delete File: ", index)?;
            index += 1;
            PatchOperation::Delete(DeleteFile { path })
        } else if let Some(path) = marker_argument(header, UPDATE_FILE_MARKER) {
            index = parse_update_file(&lines, end, index, path, &mut operations)?;
            continue;
        } else if header == END_OF_FILE_MARKER {
            bail!(
                "'{END_OF_FILE_MARKER}' at patch line {} must end an update hunk.",
                index + 1
            );
        } else if header == END_PATCH_MARKER {
            bail!(
                "'{END_PATCH_MARKER}' at patch line {} is followed by more patch content.",
                index + 1
            );
        } else {
            bail!(
                "Invalid patch line {}: {header:?}. Expected '*** Add File: ', '*** Delete File: ', or '*** Update File: '.",
                index + 1
            );
        };
        operations.push(operation);
    }
    if operations.is_empty() {
        bail!("The patch contains no file operations.");
    }
    let patch = Patch { operations };
    validate_patch(&patch)?;
    Ok(patch)
}

fn parse_add_file(
    lines: &[String],
    end: usize,
    header_index: usize,
    path: &str,
    operations: &mut Vec<PatchOperation>,
) -> Result<usize> {
    let path = require_patch_path(path, ADD_FILE_MARKER, header_index)?;
    let mut index = header_index + 1;
    let mut added = Vec::new();
    while index < end {
        let line = &lines[index];
        if is_marker(line) {
            break;
        }
        let Some(content) = line.strip_prefix('+') else {
            bail!(
                "Add File line {} for {path:?} must start with '+', found {line:?}.",
                index + 1
            );
        };
        added.push(content.to_owned());
        index += 1;
    }
    operations.push(PatchOperation::Add(AddFile { path, lines: added }));
    Ok(index)
}

fn parse_update_file(
    lines: &[String],
    end: usize,
    header_index: usize,
    path: &str,
    operations: &mut Vec<PatchOperation>,
) -> Result<usize> {
    let path = require_patch_path(path, UPDATE_FILE_MARKER, header_index)?;
    let mut index = header_index + 1;
    let mut move_to = None;
    if index < end
        && let Some(target) = marker_argument(lines[index].as_str(), MOVE_TO_MARKER)
    {
        let target = require_patch_path(target, MOVE_TO_MARKER, index)?;
        if target == path {
            bail!(
                "Update at patch line {} moves {path:?} onto itself.",
                index + 1
            );
        }
        move_to = Some(target);
        index += 1;
    }

    let mut chunks: Vec<UpdateChunk> = Vec::new();
    let mut current: Option<UpdateChunk> = None;
    while index < end {
        let line = &lines[index];
        let trimmed = line.trim();
        if trimmed == END_PATCH_MARKER || (is_marker(line) && trimmed != END_OF_FILE_MARKER) {
            break;
        }
        if trimmed == END_OF_FILE_MARKER {
            let chunk = current.as_mut().with_context(|| {
                format!(
                    "'{END_OF_FILE_MARKER}' at patch line {} has no hunk",
                    index + 1
                )
            })?;
            chunk.end_of_file = true;
            index += 1;
            // The end-of-file marker closes this file's hunks; nothing may follow
            // it before the next file header.
            if index < end && !is_marker(&lines[index]) {
                bail!(
                    "Unexpected line {} after '{END_OF_FILE_MARKER}' for {path:?}: {:?}.",
                    index + 1,
                    lines[index]
                );
            }
            break;
        }
        if let Some(context) = line.strip_prefix(CHANGE_CONTEXT_MARKER) {
            if let Some(chunk) = current.take() {
                chunks.push(chunk);
            }
            let context = context.trim();
            current = Some(UpdateChunk {
                context: (!context.is_empty()).then(|| context.to_owned()),
                lines: Vec::new(),
                end_of_file: false,
                patch_line: index + 1,
            });
            index += 1;
            continue;
        }
        let change = match line.chars().next() {
            Some('+') => ChangeLine::Add(line[1..].to_owned()),
            Some('-') => ChangeLine::Remove(line[1..].to_owned()),
            Some(' ') => ChangeLine::Context(line[1..].to_owned()),
            _ => bail!(
                "Invalid patch line {}: {line:?}. Update lines must start with '+', '-', or ' ', or be a '*** ' header.",
                index + 1
            ),
        };
        current
            .get_or_insert_with(|| UpdateChunk {
                context: None,
                lines: Vec::new(),
                end_of_file: false,
                patch_line: index + 1,
            })
            .lines
            .push(change);
        index += 1;
    }
    if let Some(chunk) = current.take() {
        chunks.push(chunk);
    }
    operations.push(PatchOperation::Update(UpdateFile {
        path,
        move_to,
        chunks,
    }));
    Ok(index)
}

/// Split the patch into lines exactly as sent.
///
/// Codex reads the patch verbatim: the first line must be `*** Begin Patch` and
/// the last `*** End Patch`, so a wrapper the model adds (a code fence, a blank
/// lead-in) is an error rather than something to strip.
fn patch_lines(input: &str) -> Vec<String> {
    input
        .lines()
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_owned())
        .collect()
}

/// Whether a line opens a patch header.
///
/// Only an unindented `*** ` counts: a context or added line whose own text
/// begins with `***` is content, and Codex reads it that way too.
fn is_marker(line: &str) -> bool {
    line.starts_with("*** ")
}

/// The text after a header marker, tolerant of a missing space and of spaces
/// around the value so `*** Add File:` with no path still reads as that header.
fn marker_argument<'a>(line: &'a str, marker: &str) -> Option<&'a str> {
    line.strip_prefix(marker).map(str::trim_start)
}

fn require_patch_path(path: &str, marker: &str, index: usize) -> Result<String> {
    if path.is_empty() {
        bail!(
            "Patch line {} is missing a file path after {marker:?}.",
            index + 1
        );
    }
    Ok(path.to_owned())
}

fn validate_patch(patch: &Patch) -> Result<()> {
    for operation in &patch.operations {
        let PatchOperation::Update(update) = operation else {
            continue;
        };
        if update.chunks.is_empty() {
            bail!(
                "Update File for {:?} contains no hunks; every update needs at least one hunk.",
                update.path
            );
        }
        let mut chunks_with_changes = 0;
        // `*** End of File` closes its file's hunks while parsing, so a chunk
        // carrying it is always the last one here.
        for chunk in &update.chunks {
            if chunk.changes_content() {
                chunks_with_changes += 1;
                if chunk.old_lines().is_empty() {
                    bail!(
                        "Hunk at patch line {} for {:?} has no context or removed lines. End a hunk with context to show where its added lines belong.",
                        chunk.patch_line,
                        update.path
                    );
                }
            } else if chunk.first_present_line().is_none() && chunk.old_lines().is_empty() {
                bail!(
                    "Hunk at patch line {} for {:?} is empty.",
                    chunk.patch_line,
                    update.path
                );
            }
        }
        if chunks_with_changes == 0 {
            bail!(
                "Update File for {:?} has no added or removed lines.",
                update.path
            );
        }
    }
    Ok(())
}

/// Detect two `*** Add File:` entries for one path.
///
/// This is the only duplicate Codex rejects (`Add File Error: Duplicate Path`).
/// Every other combination runs in patch order, so an update followed by another
/// update, or an update followed by a delete, is a sequence rather than an error.
pub(crate) fn duplicate_add_path(patch: &Patch) -> Option<&str> {
    let mut seen = std::collections::HashSet::<&str>::new();
    patch
        .operations
        .iter()
        .filter_map(|operation| match operation {
            PatchOperation::Add(file) => Some(file.path.as_str()),
            PatchOperation::Delete(_) | PatchOperation::Update(_) => None,
        })
        .find(|path| !seen.insert(*path))
}
