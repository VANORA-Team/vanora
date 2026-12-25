//! `edit` tool: text replacement with diff reporting.

use super::{
    ensure_target_not_protected,
    read::explain_read_error,
    string_arg,
    write::{editor_diff, write_file_with_guard},
};
use crate::runtime::{
    AgentEvent, CancellationToken,
    tool_fs::{EditReadStatus, ToolWorkspace},
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::ops::Range;
use unicode_normalization::UnicodeNormalization;

pub(super) struct EditFileOutput {
    pub(super) content: String,
    pub(super) details: Value,
}

pub(super) async fn edit_file(
    input: &Value,
    call_id: &str,
    workspace: &ToolWorkspace,
    cancellation: &CancellationToken,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> Result<EditFileOutput> {
    let path_arg = string_arg(input, "path")?;
    // Edits are writes: resolve through the write boundary so an in-workspace
    // symlink cannot redirect them outside the workspace. An existing target
    // still resolves to its canonical path.
    let path = workspace
        .file_system
        .resolve_for_write(&workspace.root, path_arg)
        .await?;
    ensure_target_not_protected(&path)?;
    workspace.check_target(path_arg, &path)?;
    let write_guard = tokio::select! {
        biased;
        _ = cancellation.cancelled() => bail!("Operation aborted"),
        guard = workspace.lock_path(&path) => guard,
    };
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }
    let edits = parse_edit_replacements(input)?;
    let raw_content = match workspace.file_system.read_text(&path).await {
        Ok(content) => content,
        Err(error) => {
            let error = error.context(format!("read {} as UTF-8 text", path.as_str()));
            return Err(explain_read_error(workspace, path_arg, &path, error).await);
        }
    };
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }
    let edit_status = if workspace.has_read_tracking() {
        let current_sha256: [u8; 32] = Sha256::digest(raw_content.as_bytes()).into();
        workspace.check_targeted_edit(&path, current_sha256)?
    } else {
        EditReadStatus::Untracked
    };
    let disk_note = disk_changed_suffix(edit_status);
    let (bom, edit_content) = raw_content
        .strip_prefix('\u{feff}')
        .map_or(("", raw_content.as_str()), |content| ("\u{feff}", content));
    let normalized = NormalizedFileContent::new(edit_content);
    let content = &normalized.text;
    let normalized_edits = edits
        .iter()
        .map(|(old_text, new_text)| {
            (
                normalize_edit_newlines(old_text),
                normalize_edit_newlines(new_text),
            )
        })
        .collect::<Vec<_>>();

    for (edit_index, (old_text, _)) in normalized_edits.iter().enumerate() {
        if old_text.is_empty() {
            if edits.len() == 1 {
                bail!("oldText must not be empty in {path_arg}.");
            }
            bail!("edits[{edit_index}].oldText must not be empty in {path_arg}.");
        }
    }

    let mut fuzzy_index: Option<FuzzyNormalizedContent> = None;
    let mut replacements = Vec::with_capacity(normalized_edits.len());
    for (edit_index, (old_text, new_text)) in normalized_edits.iter().enumerate() {
        let exact_index = content.find(old_text);
        let fuzzy_count = count_fuzzy_occurrences(content, old_text);
        let (match_index, match_length) = if let Some(index) = exact_index {
            if fuzzy_count > 1 {
                if edits.len() == 1 {
                    bail!(
                        "Found {fuzzy_count} occurrences of the text in {path_arg}. The text must be unique.{disk_note}"
                    );
                }
                bail!(
                    "Found {fuzzy_count} occurrences of edits[{edit_index}] in {path_arg}. Each oldText must be unique.{disk_note}"
                );
            }
            (index, old_text.len())
        } else {
            let fuzzy = fuzzy_index.get_or_insert_with(|| FuzzyNormalizedContent::new(content));
            let fuzzy_old_text = normalize_for_fuzzy_match(old_text);
            let fuzzy_match = (!fuzzy_old_text.is_empty())
                .then(|| fuzzy.text.find(&fuzzy_old_text))
                .flatten();
            let Some(fuzzy_start) = fuzzy_match else {
                if edits.len() == 1 {
                    bail!(
                        "Could not find the exact text in {path_arg}. The old text must match exactly including all whitespace and newlines.{disk_note}"
                    );
                }
                bail!(
                    "Could not find edits[{edit_index}] in {path_arg}. The oldText must match exactly including all whitespace and newlines.{disk_note}"
                );
            };
            let occurrences = count_overlapping_occurrences(&fuzzy.text, &fuzzy_old_text);
            if occurrences > 1 {
                if edits.len() == 1 {
                    bail!(
                        "Found {occurrences} occurrences of the text in {path_arg}. The text must be unique.{disk_note}"
                    );
                }
                bail!(
                    "Found {occurrences} occurrences of edits[{edit_index}] in {path_arg}. Each oldText must be unique.{disk_note}"
                );
            }
            let fuzzy_end = fuzzy_start + fuzzy_old_text.len();
            if let Some((orig_start, orig_end)) = fuzzy.map_exact_span(fuzzy_start, fuzzy_end) {
                (orig_start, orig_end - orig_start)
            } else {
                let widened = widen_fuzzy_replacements(
                    content,
                    &fuzzy.text,
                    &[EditReplacement {
                        match_index: fuzzy_start,
                        match_length: fuzzy_old_text.len(),
                        edit_index,
                        new_text: new_text.clone(),
                    }],
                )?;
                let replacement = widened
                    .into_iter()
                    .next()
                    .context("fuzzy replacement produced no target span")?;
                replacements.push(replacement);
                continue;
            }
        };

        replacements.push(EditReplacement {
            match_index,
            match_length,
            edit_index,
            new_text: new_text.clone(),
        });
    }

    replacements.sort_by_key(|replacement| replacement.match_index);
    for pair in replacements.windows(2) {
        let previous = &pair[0];
        let current = &pair[1];
        if previous.match_index + previous.match_length > current.match_index {
            bail!(
                "edits[{}] and edits[{}] overlap in {path_arg}. Merge them into one edit or target disjoint regions.",
                previous.edit_index,
                current.edit_index
            );
        }
    }

    let base_replacements = replacements;
    let new_content = apply_text_replacements(content, &base_replacements);
    if new_content == *content {
        if edits.len() == 1 {
            bail!(
                "No changes made to {path_arg}. The replacement produced identical content. This might indicate an issue with special characters or the text not existing as expected."
            );
        }
        bail!("No changes made to {path_arg}. The replacements produced identical content.");
    }
    let diff = generate_edit_diff(path_arg, content, &new_content, &base_replacements);
    let mut details = json!({
        "diff": diff.diff,
        "patch": diff.patch,
        "firstChangedLine": diff.first_changed_line,
        "editDiff": {
            "path": path_arg,
            "replacementCount": edits.len(),
            "addedLines": diff.added_lines,
            "removedLines": diff.removed_lines,
        }
    });
    emit_event(AgentEvent::ToolCallPreview {
        id: call_id.to_owned(),
        details: details.clone(),
    })?;
    let updated_content = format!(
        "{bom}{}",
        apply_edit_replacements_to_original(edit_content, &normalized, &base_replacements)
    );
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }
    if let Some(previous) = workspace
        .editor_write_base(&path, Some(&raw_content), cancellation)
        .await?
        && let Some(editor_diff) = editor_diff(&path, previous.as_deref(), &updated_content)
        && let (Some(detail), Some(editor_diff)) =
            (details["editDiff"].as_object_mut(), editor_diff.as_object())
    {
        detail.extend(editor_diff.clone());
    }
    let updated_bytes = updated_content.into_bytes();
    // Hash before moving the buffer into the write worker to avoid cloning it.
    let updated_sha256: Option<[u8; 32]> = workspace
        .has_read_tracking()
        .then(|| Sha256::digest(&updated_bytes).into());
    write_file_with_guard(
        workspace,
        &path,
        updated_bytes,
        write_guard,
        cancellation,
        false,
    )
    .await?;
    if let Some(sha256) = updated_sha256 {
        workspace.record_full_read(&path, sha256);
    }
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }
    Ok(EditFileOutput {
        content: format!(
            "Successfully replaced {} block(s) in {path_arg}.",
            edits.len()
        ),
        details,
    })
}

fn disk_changed_suffix(status: EditReadStatus) -> &'static str {
    if status == EditReadStatus::ExternalDiskChange {
        " The file changed on disk since your last read; re-read it with `read` before retrying."
    } else {
        ""
    }
}

/// Text used for edit matching, with normalized byte offsets mapped back to the
/// original file so untouched LF and CRLF line endings can be preserved.
struct NormalizedFileContent {
    text: String,
    original_offsets: Vec<usize>,
}

#[derive(Clone)]
struct EditReplacement {
    match_index: usize,
    match_length: usize,
    edit_index: usize,
    new_text: String,
}

struct EditDiff {
    diff: String,
    patch: String,
    added_lines: usize,
    removed_lines: usize,
    first_changed_line: Option<usize>,
}

struct DiffLineSpan {
    text: Range<usize>,
    end: usize,
    terminated: bool,
}

#[derive(Clone, Copy)]
enum EditDiffOpKind {
    Context,
    Added,
    Removed,
}

#[derive(Clone, Copy)]
struct EditDiffOp {
    kind: EditDiffOpKind,
    old_line: usize,
    new_line: usize,
}

struct EditDiffWindow {
    old_lines: Range<usize>,
    new_lines: Range<usize>,
}

const EDIT_DIFF_OUTPUT_CONTEXT_LINES: usize = 4;

const EDIT_DIFF_WINDOW_MARGIN_LINES: usize = 32;

const MAX_EDIT_DIFF_LCS_CELLS: usize = 1_000_000;

const MAX_EDIT_DIFF_MYERS_TRACE_CELLS: usize = 2_000_000;

fn generate_edit_diff(
    path: &str,
    old_content: &str,
    new_content: &str,
    replacements: &[EditReplacement],
) -> EditDiff {
    let old_spans = edit_diff_line_spans(old_content);
    let new_spans = edit_diff_line_spans(new_content);
    let windows = edit_diff_windows(&old_spans, &new_spans, replacements);
    let line_width = old_spans.len().max(new_spans.len()).to_string().len();
    let mut display_lines = Vec::new();
    let mut patch_lines = vec![format!("--- {path}"), format!("+++ {path}")];
    let mut added_lines = 0;
    let mut removed_lines = 0;
    let mut first_changed_line = None;
    let skip_marker = format!(" {:>line_width$} ...", "", line_width = line_width);

    for (window_index, window) in windows.iter().enumerate() {
        let operations =
            edit_diff_operations(old_content, new_content, &old_spans, &new_spans, window);
        if window_index > 0 {
            push_edit_diff_skip_marker(&mut display_lines, &skip_marker);
        }

        let hunks = edit_diff_hunk_ranges(&operations, EDIT_DIFF_OUTPUT_CONTEXT_LINES);
        let mut previous_hunk_end = 0;
        for hunk in hunks {
            if hunk.start > previous_hunk_end {
                push_edit_diff_skip_marker(&mut display_lines, &skip_marker);
            }
            let hunk_operations = &operations[hunk.clone()];
            let first_operation = hunk_operations
                .first()
                .expect("edit diff hunk contains a change");
            let old_count = hunk_operations
                .iter()
                .filter(|operation| !matches!(operation.kind, EditDiffOpKind::Added))
                .count();
            let new_count = hunk_operations
                .iter()
                .filter(|operation| !matches!(operation.kind, EditDiffOpKind::Removed))
                .count();
            let old_start = if old_count == 0 {
                first_operation.old_line
            } else {
                first_operation.old_line + 1
            };
            let new_start = if new_count == 0 {
                first_operation.new_line
            } else {
                first_operation.new_line + 1
            };
            patch_lines.push(format!(
                "@@ -{old_start},{old_count} +{new_start},{new_count} @@"
            ));

            for operation in hunk_operations {
                match operation.kind {
                    EditDiffOpKind::Context => {
                        let old_line = &old_spans[operation.old_line];
                        let line_number = operation.old_line + 1;
                        let body = &old_content[old_line.text.clone()];
                        display_lines.push(format!(
                            " {:>line_width$} {body}",
                            line_number,
                            line_width = line_width
                        ));
                        patch_lines.push(format!(" {body}"));
                        if !old_line.terminated {
                            patch_lines.push("\\ No newline at end of file".to_owned());
                        }
                    }
                    EditDiffOpKind::Removed => {
                        let old_line = &old_spans[operation.old_line];
                        let line_number = operation.old_line + 1;
                        let body = &old_content[old_line.text.clone()];
                        first_changed_line.get_or_insert(operation.new_line + 1);
                        removed_lines += 1;
                        display_lines.push(format!(
                            "-{line_number:>line_width$} {body}",
                            line_width = line_width
                        ));
                        patch_lines.push(format!("-{body}"));
                        if !old_line.terminated {
                            patch_lines.push("\\ No newline at end of file".to_owned());
                        }
                    }
                    EditDiffOpKind::Added => {
                        let new_line = &new_spans[operation.new_line];
                        let line_number = operation.new_line + 1;
                        let body = &new_content[new_line.text.clone()];
                        first_changed_line.get_or_insert(line_number);
                        added_lines += 1;
                        display_lines.push(format!(
                            "+{line_number:>line_width$} {body}",
                            line_width = line_width
                        ));
                        patch_lines.push(format!("+{body}"));
                        if !new_line.terminated {
                            patch_lines.push("\\ No newline at end of file".to_owned());
                        }
                    }
                }
            }
            previous_hunk_end = hunk.end;
        }
        if previous_hunk_end < operations.len() {
            push_edit_diff_skip_marker(&mut display_lines, &skip_marker);
        }
    }

    EditDiff {
        diff: display_lines.join("\n"),
        patch: patch_lines.join("\n"),
        added_lines,
        removed_lines,
        first_changed_line,
    }
}

fn push_edit_diff_skip_marker(lines: &mut Vec<String>, marker: &str) {
    if lines.last().is_none_or(|line| line != marker) {
        lines.push(marker.to_owned());
    }
}

fn edit_diff_hunk_ranges(operations: &[EditDiffOp], context_lines: usize) -> Vec<Range<usize>> {
    let mut changes = operations
        .iter()
        .enumerate()
        .filter(|(_, operation)| !matches!(operation.kind, EditDiffOpKind::Context))
        .map(|(index, _)| index);
    let Some(mut first_change) = changes.next() else {
        return Vec::new();
    };
    let mut last_change = first_change;
    let mut hunks = Vec::new();
    // Merge changes when their context ranges overlap or touch.
    let context_gap_limit = context_lines.saturating_mul(2);

    for change in changes {
        let unchanged_lines = change.saturating_sub(last_change + 1);
        if unchanged_lines <= context_gap_limit {
            last_change = change;
            continue;
        }
        hunks.push(
            first_change.saturating_sub(context_lines)
                ..(last_change + 1 + context_lines).min(operations.len()),
        );
        first_change = change;
        last_change = change;
    }
    hunks.push(
        first_change.saturating_sub(context_lines)
            ..(last_change + 1 + context_lines).min(operations.len()),
    );
    hunks
}

fn edit_diff_line_spans(content: &str) -> Vec<DiffLineSpan> {
    let mut spans = Vec::new();
    let mut start = 0;
    for (index, byte) in content.bytes().enumerate() {
        if byte == b'\n' {
            spans.push(DiffLineSpan {
                text: start..index,
                end: index + 1,
                terminated: true,
            });
            start = index + 1;
        }
    }
    if start < content.len() {
        spans.push(DiffLineSpan {
            text: start..content.len(),
            end: content.len(),
            terminated: false,
        });
    }
    spans
}

fn edit_diff_line_at(spans: &[DiffLineSpan], offset: usize) -> usize {
    spans
        .iter()
        .position(|line| line.end > offset)
        .unwrap_or_else(|| spans.len().saturating_sub(1))
}

fn edit_diff_windows(
    old_spans: &[DiffLineSpan],
    new_spans: &[DiffLineSpan],
    replacements: &[EditReplacement],
) -> Vec<EditDiffWindow> {
    let mut windows: Vec<EditDiffWindow> = Vec::new();
    let mut byte_delta = 0_isize;
    for replacement in replacements {
        let old_start_line = edit_diff_line_at(old_spans, replacement.match_index);
        let old_end_line = edit_diff_line_at(
            old_spans,
            replacement.match_index + replacement.match_length - 1,
        );
        let new_start_offset = replacement.match_index.saturating_add_signed(byte_delta);
        let new_end_offset = new_start_offset + replacement.new_text.len().saturating_sub(1);
        let new_start_line = edit_diff_line_at(new_spans, new_start_offset);
        let new_end_line = edit_diff_line_at(new_spans, new_end_offset);
        let window = EditDiffWindow {
            old_lines: old_start_line.saturating_sub(EDIT_DIFF_WINDOW_MARGIN_LINES)
                ..(old_end_line + 1 + EDIT_DIFF_WINDOW_MARGIN_LINES).min(old_spans.len()),
            new_lines: new_start_line.saturating_sub(EDIT_DIFF_WINDOW_MARGIN_LINES)
                ..(new_end_line + 1 + EDIT_DIFF_WINDOW_MARGIN_LINES).min(new_spans.len()),
        };
        if let Some(previous) = windows.last_mut()
            && window.old_lines.start <= previous.old_lines.end
        {
            previous.old_lines.end = previous.old_lines.end.max(window.old_lines.end);
            previous.new_lines.end = previous.new_lines.end.max(window.new_lines.end);
        } else {
            windows.push(window);
        }
        byte_delta += replacement.new_text.len() as isize - replacement.match_length as isize;
    }

    windows
}

fn edit_diff_operations(
    old_content: &str,
    new_content: &str,
    old_spans: &[DiffLineSpan],
    new_spans: &[DiffLineSpan],
    window: &EditDiffWindow,
) -> Vec<EditDiffOp> {
    let old_lines = &old_spans[window.old_lines.clone()];
    let new_lines = &new_spans[window.new_lines.clone()];
    let old_count = old_lines.len();
    let new_count = new_lines.len();
    let mut operations = Vec::with_capacity(old_count + new_count);
    let cells = old_count.saturating_mul(new_count);

    if cells > MAX_EDIT_DIFF_LCS_CELLS {
        if let Some(operations) =
            edit_diff_myers_operations(old_content, new_content, old_lines, new_lines, window)
        {
            return operations;
        }

        operations.extend((0..old_count).map(|index| EditDiffOp {
            kind: EditDiffOpKind::Removed,
            old_line: window.old_lines.start + index,
            new_line: window.new_lines.start,
        }));
        operations.extend((0..new_count).map(|index| EditDiffOp {
            kind: EditDiffOpKind::Added,
            old_line: window.old_lines.end,
            new_line: window.new_lines.start + index,
        }));
        return operations;
    }

    let width = new_count + 1;
    let mut lcs = vec![0_usize; (old_count + 1) * width];
    for old_index in (0..old_count).rev() {
        for new_index in (0..new_count).rev() {
            let old_line = &old_lines[old_index];
            let new_line = &new_lines[new_index];
            let old_text = &old_content[old_line.text.clone()];
            let new_text = &new_content[new_line.text.clone()];
            lcs[old_index * width + new_index] = if old_text == new_text
                && old_line.terminated == new_line.terminated
            {
                lcs[(old_index + 1) * width + new_index + 1] + 1
            } else {
                lcs[(old_index + 1) * width + new_index].max(lcs[old_index * width + new_index + 1])
            };
        }
    }

    let (mut old_index, mut new_index) = (0, 0);
    while old_index < old_count || new_index < new_count {
        if old_index < old_count
            && new_index < new_count
            && old_content[old_lines[old_index].text.clone()]
                == new_content[new_lines[new_index].text.clone()]
            && old_lines[old_index].terminated == new_lines[new_index].terminated
        {
            operations.push(EditDiffOp {
                kind: EditDiffOpKind::Context,
                old_line: window.old_lines.start + old_index,
                new_line: window.new_lines.start + new_index,
            });
            old_index += 1;
            new_index += 1;
        } else if old_index < old_count
            && (new_index == new_count
                || lcs[(old_index + 1) * width + new_index]
                    >= lcs[old_index * width + new_index + 1])
        {
            operations.push(EditDiffOp {
                kind: EditDiffOpKind::Removed,
                old_line: window.old_lines.start + old_index,
                new_line: window.new_lines.start + new_index,
            });
            old_index += 1;
        } else {
            operations.push(EditDiffOp {
                kind: EditDiffOpKind::Added,
                old_line: window.old_lines.start + old_index,
                new_line: window.new_lines.start + new_index,
            });
            new_index += 1;
        }
    }
    operations
}

fn edit_diff_myers_operations(
    old_content: &str,
    new_content: &str,
    old_lines: &[DiffLineSpan],
    new_lines: &[DiffLineSpan],
    window: &EditDiffWindow,
) -> Option<Vec<EditDiffOp>> {
    let old_count = old_lines.len();
    let new_count = new_lines.len();
    let max_distance = old_count.checked_add(new_count)?;
    let mut trace = vec![vec![Some(0)]];
    let mut trace_cells = 1usize;
    let mut common_prefix = 0usize;
    while common_prefix < old_count
        && common_prefix < new_count
        && edit_diff_lines_equal(
            old_content,
            new_content,
            old_lines,
            new_lines,
            common_prefix,
            common_prefix,
        )
    {
        common_prefix += 1;
    }
    trace[0][0] = Some(common_prefix);
    if common_prefix == old_count && common_prefix == new_count {
        return Some(
            (0..common_prefix)
                .map(|index| EditDiffOp {
                    kind: EditDiffOpKind::Context,
                    old_line: window.old_lines.start + index,
                    new_line: window.new_lines.start + index,
                })
                .collect(),
        );
    }

    for distance in 1..=max_distance {
        let level_cells = distance.checked_add(1)?;
        trace_cells = trace_cells.checked_add(level_cells)?;
        if trace_cells > MAX_EDIT_DIFF_MYERS_TRACE_CELLS {
            return None;
        }

        let distance_signed = isize::try_from(distance).ok()?;
        let previous = trace.last()?;
        let mut current = Vec::with_capacity(level_cells);
        let mut diagonal = -distance_signed;
        while diagonal <= distance_signed {
            let remove_x = edit_diff_myers_frontier_x(previous, distance - 1, diagonal - 1)
                .filter(|x| *x < old_count);
            let add_x =
                edit_diff_myers_frontier_x(previous, distance - 1, diagonal + 1).and_then(|x| {
                    let previous_y = isize::try_from(x).ok()? - (diagonal + 1);
                    let new_count = isize::try_from(new_count).ok()?;
                    (previous_y >= 0 && previous_y < new_count).then_some(x)
                });

            let use_add = match (remove_x, add_x) {
                (None, None) => {
                    current.push(None);
                    diagonal += 2;
                    continue;
                }
                (None, Some(_)) => true,
                (Some(_), None) => false,
                (Some(remove), Some(add)) => remove < add,
            };
            let (mut x, y) = if use_add {
                let x = add_x?;
                let y = isize::try_from(x).ok()? - diagonal;
                (x, y)
            } else {
                let x = remove_x?.checked_add(1)?;
                let y = isize::try_from(x).ok()? - diagonal;
                (x, y)
            };
            if y < 0 {
                current.push(None);
                diagonal += 2;
                continue;
            }
            let mut y = usize::try_from(y).ok()?;

            while x < old_count
                && y < new_count
                && edit_diff_lines_equal(old_content, new_content, old_lines, new_lines, x, y)
            {
                x += 1;
                y += 1;
            }

            if x > old_count || y > new_count {
                current.push(None);
                diagonal += 2;
                continue;
            }

            if x == old_count && y == new_count {
                return Some(edit_diff_myers_backtrack(
                    old_lines, new_lines, window, &trace, distance, x, y,
                ));
            }

            current.push(Some(x));
            diagonal += 2;
        }
        trace.push(current);
    }

    None
}

fn edit_diff_myers_frontier_x(
    frontier: &[Option<usize>],
    distance: usize,
    diagonal: isize,
) -> Option<usize> {
    let distance = isize::try_from(distance).ok()?;
    if diagonal < -distance || diagonal > distance || (distance - diagonal).rem_euclid(2) != 0 {
        return None;
    }
    let index = usize::try_from((diagonal + distance) / 2).ok()?;
    frontier.get(index).copied().flatten()
}

fn edit_diff_lines_equal(
    old_content: &str,
    new_content: &str,
    old_lines: &[DiffLineSpan],
    new_lines: &[DiffLineSpan],
    old_index: usize,
    new_index: usize,
) -> bool {
    old_content[old_lines[old_index].text.clone()] == new_content[new_lines[new_index].text.clone()]
        && old_lines[old_index].terminated == new_lines[new_index].terminated
}

fn edit_diff_myers_backtrack(
    old_lines: &[DiffLineSpan],
    new_lines: &[DiffLineSpan],
    window: &EditDiffWindow,
    trace: &[Vec<Option<usize>>],
    distance: usize,
    mut x: usize,
    mut y: usize,
) -> Vec<EditDiffOp> {
    let mut reversed = Vec::with_capacity(old_lines.len() + new_lines.len());
    for current_distance in (1..=distance).rev() {
        let previous_distance = current_distance - 1;
        let diagonal =
            isize::try_from(x).unwrap_or(isize::MAX) - isize::try_from(y).unwrap_or(isize::MAX);
        let previous = &trace[previous_distance];
        let remove_x = edit_diff_myers_frontier_x(previous, previous_distance, diagonal - 1)
            .filter(|old_x| *old_x < old_lines.len());
        let add_x =
            edit_diff_myers_frontier_x(previous, previous_distance, diagonal + 1).filter(|old_x| {
                let previous_y = isize::try_from(*old_x).unwrap_or(isize::MAX) - (diagonal + 1);
                previous_y >= 0
                    && previous_y < isize::try_from(new_lines.len()).unwrap_or(isize::MAX)
            });
        let use_add = match (remove_x, add_x) {
            (None, Some(_)) => true,
            (Some(_), None) | (None, None) => false,
            (Some(remove), Some(add)) => remove < add,
        };
        if use_add {
            let previous_x = add_x.expect("selected an available add frontier");
            let previous_y =
                usize::try_from(isize::try_from(previous_x).unwrap_or(isize::MAX) - (diagonal + 1))
                    .expect("add frontier has a nonnegative new position");
            while x > previous_x && y > previous_y + 1 {
                x -= 1;
                y -= 1;
                reversed.push(EditDiffOp {
                    kind: EditDiffOpKind::Context,
                    old_line: window.old_lines.start + x,
                    new_line: window.new_lines.start + y,
                });
            }
            reversed.push(EditDiffOp {
                kind: EditDiffOpKind::Added,
                old_line: window.old_lines.start + previous_x,
                new_line: window.new_lines.start + previous_y,
            });
            x = previous_x;
            y = previous_y;
        } else {
            let previous_x = remove_x.expect("selected an available remove frontier");
            let previous_y =
                usize::try_from(isize::try_from(previous_x).unwrap_or(isize::MAX) - (diagonal - 1))
                    .expect("remove frontier has a nonnegative new position");
            while x > previous_x + 1 && y > previous_y {
                x -= 1;
                y -= 1;
                reversed.push(EditDiffOp {
                    kind: EditDiffOpKind::Context,
                    old_line: window.old_lines.start + x,
                    new_line: window.new_lines.start + y,
                });
            }
            reversed.push(EditDiffOp {
                kind: EditDiffOpKind::Removed,
                old_line: window.old_lines.start + previous_x,
                new_line: window.new_lines.start + previous_y,
            });
            x = previous_x;
            y = previous_y;
        }
    }

    while x > 0 && y > 0 {
        x -= 1;
        y -= 1;
        reversed.push(EditDiffOp {
            kind: EditDiffOpKind::Context,
            old_line: window.old_lines.start + x,
            new_line: window.new_lines.start + y,
        });
    }
    reversed.reverse();
    reversed
}

impl NormalizedFileContent {
    fn new(original: &str) -> Self {
        let mut text = String::with_capacity(original.len());
        let mut original_offsets = vec![0; 1];
        let mut chars = original.char_indices().peekable();

        while let Some((original_start, ch)) = chars.next() {
            let original_end = if ch == '\r' {
                if chars.peek().is_some_and(|(_, next)| *next == '\n') {
                    chars
                        .next()
                        .map_or(original_start + ch.len_utf8(), |(index, next)| {
                            index + next.len_utf8()
                        })
                } else {
                    original_start + ch.len_utf8()
                }
            } else {
                original_start + ch.len_utf8()
            };
            let normalized_char = if ch == '\r' { '\n' } else { ch };
            let normalized_start = text.len();
            text.push(normalized_char);
            let normalized_end = text.len();
            if original_offsets.len() <= normalized_end {
                original_offsets.resize(normalized_end + 1, original_end);
            }
            original_offsets[normalized_start] = original_start;
            original_offsets[normalized_start + 1..normalized_end].fill(original_start);
            original_offsets[normalized_end] = original_end;
        }

        Self {
            text,
            original_offsets,
        }
    }
}

fn normalize_edit_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

struct FuzzyNormalizedContent {
    text: String,
    /// For each byte of `text`, the original `(start, end)` byte span in the
    /// input content that produced it, allowing fuzzy matches to map back to
    /// only the matched span without normalizing surrounding characters.
    byte_spans: Vec<(usize, usize)>,
}

impl FuzzyNormalizedContent {
    fn new(content: &str) -> Self {
        let mut text = String::with_capacity(content.len());
        let mut byte_spans = Vec::with_capacity(content.len());
        let mut line_start = 0usize;
        for segment in content.split_inclusive('\n') {
            let (orig_line, has_newline) = match segment.strip_suffix('\n') {
                Some(line) => (line, true),
                None => (segment, false),
            };
            let line_end = line_start + orig_line.len();
            let whole_line_norm = orig_line
                .nfkc()
                .map(normalize_fuzzy_char)
                .collect::<String>();
            let mut per_char_norm = String::with_capacity(orig_line.len());
            let mut per_char_spans = Vec::with_capacity(orig_line.len());
            for (rel_idx, ch) in orig_line.char_indices() {
                let abs_start = line_start + rel_idx;
                let abs_end = abs_start + ch.len_utf8();
                for nfkc_ch in ch.nfkc() {
                    let mapped = normalize_fuzzy_char(nfkc_ch);
                    let mut buf = [0u8; 4];
                    let encoded = mapped.encode_utf8(&mut buf);
                    per_char_norm.push_str(encoded);
                    per_char_spans.extend(std::iter::repeat_n((abs_start, abs_end), encoded.len()));
                }
            }
            if per_char_norm == whole_line_norm {
                let trimmed = per_char_norm.trim_end_matches(is_javascript_whitespace);
                text.push_str(trimmed);
                byte_spans.extend_from_slice(&per_char_spans[..trimmed.len()]);
            } else {
                let trimmed = whole_line_norm.trim_end_matches(is_javascript_whitespace);
                text.push_str(trimmed);
                byte_spans.extend(std::iter::repeat_n((line_start, line_end), trimmed.len()));
            }
            if has_newline {
                text.push('\n');
                byte_spans.push((line_end, line_end + 1));
            }
            line_start += segment.len();
        }
        Self { text, byte_spans }
    }

    fn map_exact_span(&self, fuzzy_start: usize, fuzzy_end: usize) -> Option<(usize, usize)> {
        if fuzzy_start >= fuzzy_end || fuzzy_end > self.byte_spans.len() {
            return None;
        }
        let start_span = self.byte_spans[fuzzy_start];
        let end_span = self.byte_spans[fuzzy_end - 1];
        if fuzzy_start > 0 && self.byte_spans[fuzzy_start - 1] == start_span {
            return None;
        }
        if fuzzy_end < self.byte_spans.len() && self.byte_spans[fuzzy_end] == end_span {
            return None;
        }
        Some((start_span.0, end_span.1))
    }
}

fn normalize_for_fuzzy_match(text: &str) -> String {
    let normalized = text.nfkc().collect::<String>();
    normalized
        .split('\n')
        .map(|line| {
            let normalized = line.chars().map(normalize_fuzzy_char).collect::<String>();
            normalized
                .trim_end_matches(is_javascript_whitespace)
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn normalize_fuzzy_char(ch: char) -> char {
    match ch {
        '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}' => '\'',
        '\u{201c}' | '\u{201d}' | '\u{201e}' | '\u{201f}' => '"',
        '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
        | '\u{2212}' => '-',
        '\u{00a0}' | '\u{2000}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => ' ',
        other => other,
    }
}

fn is_javascript_whitespace(ch: char) -> bool {
    matches!(
        ch,
        '\u{0009}'
            | '\u{000a}'
            | '\u{000b}'
            | '\u{000c}'
            | '\u{000d}'
            | '\u{0020}'
            | '\u{00a0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

fn count_fuzzy_occurrences(content: &str, old_text: &str) -> usize {
    let fuzzy_content = normalize_for_fuzzy_match(content);
    let fuzzy_old_text = normalize_for_fuzzy_match(old_text);
    if fuzzy_old_text.is_empty() {
        return fuzzy_content.encode_utf16().count().saturating_sub(1);
    }
    count_overlapping_occurrences(&fuzzy_content, &fuzzy_old_text)
}

/// Count matches including overlapping ones, so an `oldText` like "aa" in
/// content "aaa" reads as the two candidate positions it really has; the
/// non-overlapping scan would report one and let an ambiguous edit through.
fn count_overlapping_occurrences(haystack: &str, needle: &str) -> usize {
    if needle.is_empty() {
        return 0;
    }
    let mut count = 0;
    let mut start = 0;
    while let Some(found) = haystack[start..].find(needle) {
        count += 1;
        // Advance one character past the match start so overlaps are seen.
        let advance = haystack[start + found..]
            .chars()
            .next()
            .map_or(1, char::len_utf8);
        start += found + advance;
    }
    count
}

fn apply_text_replacements(content: &str, replacements: &[EditReplacement]) -> String {
    let mut result = content.to_owned();
    for replacement in replacements.iter().rev() {
        let start = replacement.match_index;
        result.replace_range(
            start..start + replacement.match_length,
            &replacement.new_text,
        );
    }
    result
}

fn text_line_spans(content: &str) -> Vec<(usize, usize)> {
    let mut offset = 0;
    content
        .split_inclusive('\n')
        .map(|line| {
            let span = (offset, offset + line.len());
            offset = span.1;
            span
        })
        .collect()
}

fn replacement_line_range(
    lines: &[(usize, usize)],
    replacement: &EditReplacement,
) -> Result<(usize, usize)> {
    let replacement_start = replacement.match_index;
    let replacement_end = replacement.match_index + replacement.match_length;
    let start_line = lines
        .iter()
        .position(|(start, end)| replacement_start >= *start && replacement_start < *end)
        .context("fuzzy edit match is outside the normalized content")?;
    let mut end_line = start_line;
    while end_line < lines.len() && lines[end_line].1 < replacement_end {
        end_line += 1;
    }
    if end_line >= lines.len() {
        bail!("fuzzy edit range is outside the normalized content");
    }
    Ok((start_line, end_line + 1))
}

fn widen_fuzzy_replacements(
    original_content: &str,
    fuzzy_content: &str,
    replacements: &[EditReplacement],
) -> Result<Vec<EditReplacement>> {
    let original_lines = text_line_spans(original_content);
    let fuzzy_lines = text_line_spans(fuzzy_content);
    if original_lines.len() != fuzzy_lines.len() {
        bail!("Cannot preserve unchanged lines because fuzzy matching changed the line count.");
    }

    let mut groups: Vec<(usize, usize, Vec<EditReplacement>)> = Vec::new();
    let mut sorted_replacements = replacements.to_vec();
    sorted_replacements.sort_by_key(|replacement| replacement.match_index);
    for replacement in sorted_replacements {
        let (start_line, end_line) = replacement_line_range(&fuzzy_lines, &replacement)?;
        if let Some((_, current_end, current_replacements)) = groups.last_mut()
            && start_line < *current_end
        {
            *current_end = (*current_end).max(end_line);
            current_replacements.push(replacement);
        } else {
            groups.push((start_line, end_line, vec![replacement]));
        }
    }

    let mut widened = Vec::with_capacity(groups.len());
    for (start_line, end_line, group_replacements) in groups {
        let fuzzy_start = fuzzy_lines[start_line].0;
        let fuzzy_end = fuzzy_lines[end_line - 1].1;
        let mut new_text = fuzzy_content[fuzzy_start..fuzzy_end].to_owned();
        for replacement in group_replacements.iter().rev() {
            let start = replacement.match_index - fuzzy_start;
            new_text.replace_range(
                start..start + replacement.match_length,
                &replacement.new_text,
            );
        }
        let original_start = original_lines[start_line].0;
        let original_end = original_lines[end_line - 1].1;
        widened.push(EditReplacement {
            match_index: original_start,
            match_length: original_end - original_start,
            edit_index: group_replacements[0].edit_index,
            new_text,
        });
    }
    Ok(widened)
}

fn apply_edit_replacements_to_original(
    original: &str,
    normalized: &NormalizedFileContent,
    replacements: &[EditReplacement],
) -> String {
    let mut result = original.to_owned();
    for replacement in replacements.iter().rev() {
        let original_start = normalized.original_offsets[replacement.match_index];
        let original_end =
            normalized.original_offsets[replacement.match_index + replacement.match_length];
        let line_ending = edit_line_ending_at(original, original_start);
        let new_text = normalize_edit_newlines(&replacement.new_text).replace('\n', line_ending);
        result.replace_range(original_start..original_end, &new_text);
    }
    result
}

fn edit_line_ending_at(content: &str, offset: usize) -> &str {
    let bytes = content.as_bytes();
    let next_lf = bytes
        .get(offset..)
        .and_then(|remaining| remaining.iter().position(|byte| *byte == b'\n'))
        .map(|relative| offset + relative);
    let previous_lf = bytes
        .get(..=offset.min(bytes.len().saturating_sub(1)))
        .and_then(|prefix| prefix.iter().rposition(|byte| *byte == b'\n'));
    let line_feed = next_lf.or(previous_lf);
    match line_feed {
        Some(index) if index > 0 && bytes[index - 1] == b'\r' => "\r\n",
        Some(_) => "\n",
        None if bytes.contains(&b'\r') => "\r",
        None => "\n",
    }
}

fn parse_edit_replacements(input: &Value) -> Result<Vec<(String, String)>> {
    let input = input
        .as_object()
        .context("edit tool input must be an object")?;
    if !input.get("path").is_some_and(Value::is_string) {
        bail!("edit input requires string field \"path\"");
    }
    for name in input.keys() {
        if !matches!(
            name.as_str(),
            "path" | "edits" | "oldText" | "newText" | "old_text" | "new_text"
        ) {
            bail!("edit tool input contains unknown field {name:?}");
        }
    }

    let has_camel_legacy = input.get("oldText").is_some() || input.get("newText").is_some();
    let has_snake_legacy = input.get("old_text").is_some() || input.get("new_text").is_some();
    if has_camel_legacy && has_snake_legacy {
        bail!("provide either camelCase or snake_case legacy edit fields, not both");
    }

    let legacy_replacement = if has_camel_legacy {
        Some((
            input
                .get("oldText")
                .and_then(Value::as_str)
                .context("edit input requires string field \"oldText\"")?
                .to_owned(),
            input
                .get("newText")
                .and_then(Value::as_str)
                .context("edit input requires string field \"newText\"")?
                .to_owned(),
        ))
    } else if has_snake_legacy {
        Some((
            input
                .get("old_text")
                .and_then(Value::as_str)
                .context("edit input requires string field \"old_text\"")?
                .to_owned(),
            input
                .get("new_text")
                .and_then(Value::as_str)
                .context("edit input requires string field \"new_text\"")?
                .to_owned(),
        ))
    } else {
        None
    };

    let mut replacements = if let Some(raw_edits) = input.get("edits") {
        let parsed;
        let edits = match raw_edits {
            Value::Array(edits) => edits.as_slice(),
            Value::String(json) => {
                parsed = serde_json::from_str::<Value>(json)
                    .context("`edits` string must contain a JSON array or edit object")?;
                match &parsed {
                    Value::Array(edits) => edits.as_slice(),
                    Value::Object(_) => std::slice::from_ref(&parsed),
                    _ => bail!("`edits` must be an array of edit objects"),
                }
            }
            Value::Object(_) => std::slice::from_ref(raw_edits),
            _ => bail!("`edits` must be an array of edit objects"),
        };
        edits
            .iter()
            .enumerate()
            .map(|(index, edit)| {
                let edit = edit
                    .as_object()
                    .with_context(|| format!("edits[{index}] must be an object"))?;
                for name in edit.keys() {
                    if !matches!(name.as_str(), "oldText" | "newText") {
                        bail!("edits[{index}] contains unknown field {name:?}");
                    }
                }
                let old_text = edit
                    .get("oldText")
                    .and_then(Value::as_str)
                    .with_context(|| format!("edits[{index}] requires string field \"oldText\""))?;
                let new_text = edit
                    .get("newText")
                    .and_then(Value::as_str)
                    .with_context(|| format!("edits[{index}] requires string field \"newText\""))?;
                Ok((old_text.to_owned(), new_text.to_owned()))
            })
            .collect::<Result<Vec<_>>>()?
    } else {
        Vec::new()
    };

    if let Some(legacy_replacement) = legacy_replacement {
        replacements.push(legacy_replacement);
    }
    if replacements.is_empty() {
        bail!("Edit tool input is invalid. edits must contain at least one replacement.");
    }
    Ok(replacements)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fuzzy_edit_scopes_normalization_to_matched_span_only() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("doc.txt");
        let initial = "Keep “smart quotes” — and replace “target” here.\nAnother line with “quotes” — untouched.\n";
        std::fs::write(&file, initial)?;
        let workspace = ToolWorkspace::local(dir.path())?;
        let cancellation = CancellationToken::new();

        edit_file(
            &json!({
                "path": "doc.txt",
                "oldText": "replace \"target\"",
                "newText": "replace \"updated\"",
            }),
            "edit-1",
            &workspace,
            &cancellation,
            &mut |_| Ok(()),
        )
        .await?;

        let updated = std::fs::read_to_string(&file)?;
        assert_eq!(
            updated,
            "Keep “smart quotes” — and replace \"updated\" here.\nAnother line with “quotes” — untouched.\n"
        );
        Ok(())
    }
    #[tokio::test]
    async fn overlapping_occurrences_of_old_text_are_refused() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("doc.txt");
        std::fs::write(&file, "aaa\n")?;
        let workspace = ToolWorkspace::local(dir.path())?;
        let cancellation = CancellationToken::new();

        // "aa" matches at two overlapping positions in "aaa", which is just
        // as ambiguous as two separate matches.
        let error = match edit_file(
            &json!({
                "path": "doc.txt",
                "oldText": "aa",
                "newText": "X",
            }),
            "edit-overlap",
            &workspace,
            &cancellation,
            &mut |_| Ok(()),
        )
        .await
        {
            Err(error) => error,
            Ok(_) => panic!("an overlapping oldText is ambiguous"),
        };
        assert!(error.to_string().contains("must be unique"), "{error:#}");
        assert_eq!(std::fs::read_to_string(&file)?, "aaa\n");
        Ok(())
    }

    #[tokio::test]
    async fn read_state_guards_unread_and_handles_external_disk_changes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("doc.txt");
        std::fs::write(&file, "alpha\nbeta\ngamma\n")?;
        let workspace = ToolWorkspace::local(dir.path())?.with_read_tracking();
        let cancellation = CancellationToken::new();

        // Unread file is blocked before matching oldText.
        let err = match edit_file(
            &json!({"path": "doc.txt", "oldText": "beta", "newText": "BETA"}),
            "edit-unread",
            &workspace,
            &cancellation,
            &mut |_| Ok(()),
        )
        .await
        {
            Err(err) => err,
            Ok(_) => panic!("unread edit should fail"),
        };
        assert!(err.to_string().contains("has not been read"), "{err:#}");

        // Record initial read, then change a non-overlapping line externally.
        let resolved = workspace.resolve_for_read("doc.txt").await?;
        workspace.record_full_read(&resolved, Sha256::digest(b"alpha\nbeta\ngamma\n").into());
        std::fs::write(&file, "ALPHA\nbeta\ngamma\n")?;

        // Unique match applies silently with zero trailing warning and updates digest.
        let output = edit_file(
            &json!({"path": "doc.txt", "oldText": "beta", "newText": "BETA"}),
            "edit-silent",
            &workspace,
            &cancellation,
            &mut |_| Ok(()),
        )
        .await?;
        assert_eq!(
            output.content,
            "Successfully replaced 1 block(s) in doc.txt."
        );
        let after = "ALPHA\nBETA\ngamma\n";
        assert_eq!(std::fs::read_to_string(&file)?, after);
        assert_eq!(
            workspace.check_targeted_edit(&resolved, Sha256::digest(after.as_bytes()).into())?,
            EditReadStatus::Fresh
        );

        // Overlapping external change enriches mismatch error with disk-change guidance.
        std::fs::write(&file, "ALPHA\nCONFLICT\ngamma\n")?;
        let err = match edit_file(
            &json!({"path": "doc.txt", "oldText": "BETA", "newText": "BETA2"}),
            "edit-conflict",
            &workspace,
            &cancellation,
            &mut |_| Ok(()),
        )
        .await
        {
            Err(err) => err,
            Ok(_) => panic!("overlapping external edit should fail"),
        };
        assert!(err.to_string().contains("changed on disk"), "{err:#}");
        assert!(err.to_string().contains("re-read"), "{err:#}");
        Ok(())
    }
}
