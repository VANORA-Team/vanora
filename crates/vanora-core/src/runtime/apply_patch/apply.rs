//! Hunk matching and text transformation for `apply_patch`.
//!
//! Files are held as their exact lines and line terminators so untouched bytes
//! survive an edit: a CRLF or mixed-ending file keeps its own endings, a UTF-8
//! BOM stays at the front, and a final line without a terminator stays that way.
//! Matching runs on line text only, then the matched region is spliced with the
//! hunk's context and added lines.

use anyhow::{Result, bail};

use super::UpdateChunk;

/// How many lines of a failed hunk are quoted back to the model.
const MAX_QUOTED_HUNK_LINES: usize = 12;

/// One line of a document with its own terminator.
struct Line {
    text: String,
    ending: String,
}

impl Line {
    fn new(text: impl Into<String>, ending: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ending: ending.into(),
        }
    }
}

/// The content an added file receives.
///
/// Every added line is terminated, matching what Codex writes and what a text
/// file normally ends with.
pub(crate) fn add_file_content(lines: &[String]) -> String {
    let mut content = String::new();
    for line in lines {
        content.push_str(line);
        content.push('\n');
    }
    content
}

/// Apply every hunk of one `*** Update File:` operation.
pub(crate) fn apply_update_chunks(
    path: &str,
    original: &str,
    chunks: &[UpdateChunk],
) -> Result<String> {
    let (bom, body) = match original.strip_prefix('\u{feff}') {
        Some(body) => ("\u{feff}", body),
        None => ("", original),
    };
    let mut lines = split_lines(body);
    let file_ending = lines
        .iter()
        .find(|line| !line.ending.is_empty())
        .map_or_else(|| "\n".to_owned(), |line| line.ending.clone());
    // Each hunk applies at or after the previous change, so hunks cannot match
    // out of order and silently rewrite the wrong region.
    let mut cursor = 0;
    for chunk in chunks {
        let old = chunk.old_lines();
        let new = chunk.new_lines();
        if old.is_empty() {
            // A context-only or add-only hunk has no anchor. `validate_patch`
            // rejects these; keep the invariant explicit for direct callers.
            bail!(
                "The hunk at patch line {} for {path} has no context or removed lines to locate it.",
                chunk.patch_line
            );
        }
        // A `@@` context only narrows where the hunk may start. Codex treats one
        // that does not appear as a hint it cannot use and searches from the
        // previous hunk instead of failing the patch, so a model that fills in a
        // section name the file no longer has still gets its hunk applied when
        // the hunk's own lines match.
        let from = match chunk.context.as_deref() {
            Some(context) => {
                find_context(&lines, context, cursor).map_or(cursor, |index| index + 1)
            }
            None => cursor,
        };
        let Some(offset) = seek_sequence(&lines, &old, from, chunk.end_of_file) else {
            bail!("{}", hunk_not_found_message(path, chunk, &old));
        };
        let start = from + offset;
        let end = start + old.len();
        let keeps_final_terminator = lines[end - 1].ending.is_empty();
        let replacement = new
            .iter()
            .enumerate()
            .map(|(index, text)| {
                let last = index + 1 == new.len();
                let ending = if last && keeps_final_terminator {
                    ""
                } else {
                    file_ending.as_str()
                };
                Line::new(*text, ending)
            })
            .collect::<Vec<_>>();
        lines.splice(start..end, replacement);
        cursor = start + new.len();
    }
    let mut content = String::with_capacity(body.len());
    content.push_str(bom);
    for line in &lines {
        content.push_str(&line.text);
        content.push_str(&line.ending);
    }
    Ok(content)
}

/// Split content into lines, keeping each line's own terminator.
fn split_lines(content: &str) -> Vec<Line> {
    let bytes = content.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0;
    for (index, byte) in bytes.iter().enumerate() {
        if *byte != b'\n' {
            continue;
        }
        if index > start && bytes[index - 1] == b'\r' {
            lines.push(Line::new(&content[start..index - 1], "\r\n"));
        } else {
            lines.push(Line::new(&content[start..index], "\n"));
        }
        start = index + 1;
    }
    if start < content.len() {
        lines.push(Line::new(&content[start..], ""));
    }
    lines
}

/// Find the line a `@@` context text names, at or after `from`.
///
/// A context is often a function signature rather than a whole line (git writes
/// one that way), so the search prefers an exact line and then accepts a line
/// that contains the text.
fn find_context(lines: &[Line], context: &str, from: usize) -> Option<usize> {
    let candidates = lines.iter().enumerate().skip(from);
    candidates
        .clone()
        .find(|(_, line)| line.text == context)
        .or_else(|| {
            candidates
                .clone()
                .find(|(_, line)| line.text.trim_end() == context.trim_end())
        })
        .or_else(|| {
            candidates
                .clone()
                .find(|(_, line)| line.text.trim() == context.trim())
        })
        .or_else(|| {
            let context = context.trim();
            candidates
                .clone()
                .find(|(_, line)| line.text.trim().contains(context))
        })
        .map(|(index, _)| index)
}

/// Locate `pattern` in `lines` at or after `from`.
///
/// Three passes mirror Codex: an exact match first, then line-end-trimmed, then
/// fully trimmed. The exact pass wins wherever it can, so a file that really
/// contains the lines is never rewritten through a looser comparison.
fn seek_sequence(
    lines: &[Line],
    pattern: &[&str],
    from: usize,
    require_end: bool,
) -> Option<usize> {
    if pattern.is_empty() || from > lines.len() || pattern.len() > lines.len() - from {
        return None;
    }
    let last_start = lines.len() - pattern.len();
    for pass in 0..3 {
        let mut start = from;
        while start <= last_start {
            if require_end && start + pattern.len() != lines.len() {
                start += 1;
                continue;
            }
            if lines[start..start + pattern.len()]
                .iter()
                .zip(pattern)
                .all(|(line, expected)| matches_pass(&line.text, expected, pass))
            {
                return Some(start - from);
            }
            start += 1;
        }
    }
    None
}

fn matches_pass(line: &str, expected: &str, pass: usize) -> bool {
    match pass {
        0 => line == expected,
        1 => line.trim_end() == expected.trim_end(),
        _ => line.trim() == expected.trim(),
    }
}

fn hunk_not_found_message(path: &str, chunk: &UpdateChunk, old: &[&str]) -> String {
    use std::fmt::Write as _;

    let mut message = format!(
        "The hunk at patch line {} does not match {path}. Expected these lines, in order:\n",
        chunk.patch_line
    );
    for line in old.iter().take(MAX_QUOTED_HUNK_LINES) {
        let _ = writeln!(message, "  {line}");
    }
    if old.len() > MAX_QUOTED_HUNK_LINES {
        let _ = writeln!(
            message,
            "  ... and {} more line(s)",
            old.len() - MAX_QUOTED_HUNK_LINES
        );
    }
    if let Some(context) = &chunk.context {
        let _ = writeln!(message, "The hunk follows the context {context:?}.");
    }
    message.push_str(
        "The file may have changed since it was read, or the context differs in whitespace or surrounding lines. Re-read the file and build the hunk from its current content.",
    );
    message
}
