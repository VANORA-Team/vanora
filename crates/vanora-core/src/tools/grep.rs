//! `grep` tool: regular expression and literal content search.

use super::{
    MAX_SEARCH_OUTPUT_BYTES, MAX_SEARCH_WALK_ENTRIES, append_notices, format_size,
    normalize_glob_pattern, number_arg, string_arg, truncate_to_complete_lines,
};
use crate::{
    CancellationToken,
    tool_fs::{ToolWalkStreamEvent, ToolWorkspace},
};
use anyhow::{Context, Result, bail};
use futures_util::{StreamExt, stream, stream::BoxStream};
use globset::{GlobBuilder, GlobMatcher};
use regex::RegexBuilder;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};

const MAX_GREP_LINE_CHARS: usize = 500;

pub(super) const MAX_GREP_LINE_BYTES: usize = 1024 * 1024;

pub(super) async fn grep_files(
    input: &Value,
    workspace: &ToolWorkspace,
    cancellation: &CancellationToken,
) -> Result<(String, Option<Value>)> {
    validate_grep_fields(input)?;
    let raw_pattern = string_arg(input, "pattern")?;
    let literal = input
        .get("literal")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let ignore_case = input
        .get("ignoreCase")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let pattern = if literal {
        regex::escape(raw_pattern)
    } else {
        raw_pattern.to_owned()
    };
    let matcher = RegexBuilder::new(&pattern)
        .case_insensitive(ignore_case)
        .build()
        .context("invalid grep regular expression")?;
    let glob = input
        .get("glob")
        .and_then(Value::as_str)
        .map(compile_grep_glob)
        .transpose()?;
    let context = number_arg(input, "context")?
        .unwrap_or(0.0)
        .floor()
        .clamp(0.0, 10_000.0) as usize;
    let effective_limit = number_arg(input, "limit")?
        .unwrap_or(100.0)
        .floor()
        .max(1.0)
        .min(usize::MAX as f64) as usize;
    let input_path = input.get("path").and_then(Value::as_str).unwrap_or(".");
    let search_path = workspace
        .file_system
        .resolve_existing(&workspace.root, input_path)
        .await?;
    let path_is_directory = workspace.file_system.is_directory(&search_path).await?;
    let mut walk_truncated = false;
    let mut files: BoxStream<'_, Result<GrepWalkEvent>> = if path_is_directory {
        let glob = glob.as_ref();
        let walk = workspace.file_system.walk_entries_stream(
            &search_path,
            MAX_SEARCH_WALK_ENTRIES,
            cancellation,
        );
        Box::pin(walk.map(move |event| {
            event.map(|event| match event {
                ToolWalkStreamEvent::Entry(entry) if !entry.is_directory && !entry.is_symlink => {
                    let matches_glob = glob.is_none_or(|glob| {
                        let candidate = if glob.match_basename {
                            entry
                                .relative_path
                                .rsplit('/')
                                .next()
                                .unwrap_or(&entry.relative_path)
                        } else {
                            &entry.relative_path
                        };
                        glob.matcher.is_match(candidate) != glob.negated
                    });
                    if matches_glob {
                        GrepWalkEvent::File {
                            path: entry.path,
                            display: entry.relative_path,
                        }
                    } else {
                        GrepWalkEvent::Skip
                    }
                }
                ToolWalkStreamEvent::Entry(_) => GrepWalkEvent::Skip,
                ToolWalkStreamEvent::Finished { truncated } => {
                    GrepWalkEvent::Finished { truncated }
                }
            })
        }))
    } else {
        let display = workspace
            .file_system
            .display_path(&workspace.root, &search_path);
        let basename = display
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(&display)
            .to_owned();
        let event = if glob
            .as_ref()
            .is_some_and(|glob| glob.matcher.is_match(&basename) == glob.negated)
        {
            GrepWalkEvent::Skip
        } else {
            GrepWalkEvent::File {
                path: search_path,
                display: basename,
            }
        };
        Box::pin(stream::iter(vec![
            Ok(event),
            Ok(GrepWalkEvent::Finished { truncated: false }),
        ]))
    };
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }

    let mut output = SearchOutput::default();
    let mut match_count = 0usize;
    let mut match_limit_reached = false;
    let mut lines_truncated = false;
    let mut overlong_lines_skipped = 0usize;
    let mut stop_search = false;
    let mut last_match_path = String::new();
    let mut last_match_trailing_end = 0u64;

    'files: while let Some(event) = files.next().await {
        let (file_path, display_path) = match event? {
            GrepWalkEvent::File { path, display } => (path, display),
            GrepWalkEvent::Skip => continue,
            GrepWalkEvent::Finished { truncated } => {
                walk_truncated = truncated;
                break;
            }
        };
        if cancellation.is_cancelled() {
            bail!("Operation aborted");
        }
        let _path_guard = tokio::select! {
            _ = cancellation.cancelled() => bail!("Operation aborted"),
            guard = workspace.lock_path(&file_path) => guard,
        };
        if cancellation.is_cancelled() {
            bail!("Operation aborted");
        }
        let file = workspace
            .file_system
            .open_read(&file_path)
            .await
            .with_context(|| format!("read {display_path}"))?;
        let mut reader = BufReader::new(file.reader);
        let is_binary = reader
            .fill_buf()
            .await
            .with_context(|| format!("read {display_path}"))?
            .iter()
            .take(1024)
            .any(|byte| *byte == 0);
        if is_binary {
            continue;
        }
        let mut line_buffer = Vec::new();
        let mut line_number = 0u64;
        let mut last_output_line = 0u64;
        let mut trailing_end = 0u64;
        let mut before_context = std::collections::VecDeque::<(u64, String)>::new();
        let mut pending_context = Vec::<(u64, String)>::new();
        let mut confirming_context = false;

        loop {
            if cancellation.is_cancelled() {
                bail!("Operation aborted");
            }
            match read_grep_line(&mut reader, &mut line_buffer, cancellation)
                .await
                .with_context(|| format!("read {display_path}"))?
            {
                GrepLineRead::Eof => break,
                GrepLineRead::Line => {}
                GrepLineRead::Skipped => {
                    line_number = line_number.saturating_add(1);
                    overlong_lines_skipped = overlong_lines_skipped.saturating_add(1);
                    continue;
                }
            }
            line_number = line_number.saturating_add(1);
            if line_buffer.last() == Some(&b'\n') {
                line_buffer.pop();
                if line_buffer.last() == Some(&b'\r') {
                    line_buffer.pop();
                }
            }
            let line = String::from_utf8_lossy(&line_buffer).into_owned();
            let is_match = matcher.is_match(&line);
            let context_line = if context > 0 {
                truncate_grep_line(&line).0
            } else {
                String::new()
            };

            if confirming_context {
                output.push_grep_line(
                    &display_path,
                    line_number,
                    &line,
                    false,
                    &mut lines_truncated,
                );
                last_output_line = line_number;
                if line_number >= last_match_trailing_end {
                    stop_search = true;
                    break;
                }
                continue;
            }

            if match_count >= effective_limit && is_match {
                match_limit_reached = true;
                if display_path == last_match_path && line_number <= trailing_end {
                    for (number, text) in pending_context.drain(..) {
                        output.push_grep_line(
                            &display_path,
                            number,
                            &text,
                            false,
                            &mut lines_truncated,
                        );
                        last_output_line = number;
                    }
                    if line_number > last_output_line {
                        output.push_grep_line(
                            &display_path,
                            line_number,
                            &context_line,
                            false,
                            &mut lines_truncated,
                        );
                        last_output_line = line_number;
                    }
                    confirming_context = true;
                    if line_number >= last_match_trailing_end {
                        stop_search = true;
                        break;
                    }
                    continue;
                }
                break 'files;
            }

            if is_match {
                for (number, text) in pending_context.drain(..) {
                    output.push_grep_line(
                        &display_path,
                        number,
                        &text,
                        false,
                        &mut lines_truncated,
                    );
                    last_output_line = number;
                }
                if context > 0 {
                    for (number, text) in &before_context {
                        if *number > last_output_line && *number < line_number {
                            output.push_grep_line(
                                &display_path,
                                *number,
                                text,
                                false,
                                &mut lines_truncated,
                            );
                            last_output_line = *number;
                        }
                    }
                }
                output.push_grep_line(
                    &display_path,
                    line_number,
                    &line,
                    true,
                    &mut lines_truncated,
                );
                last_output_line = line_number;
                match_count += 1;
                trailing_end = line_number.saturating_add(context as u64);
                last_match_path.clone_from(&display_path);
                last_match_trailing_end = trailing_end;
            } else if match_count > 0
                && display_path == last_match_path
                && line_number <= trailing_end
            {
                pending_context.push((line_number, context_line.clone()));
            } else if !pending_context.is_empty() {
                for (number, text) in pending_context.drain(..) {
                    output.push_grep_line(
                        &display_path,
                        number,
                        &text,
                        false,
                        &mut lines_truncated,
                    );
                    last_output_line = number;
                }
            }

            if context > 0 {
                before_context.push_back((line_number, context_line));
                while before_context.len() > context {
                    before_context.pop_front();
                }
            }
            if match_count >= effective_limit
                && display_path == last_match_path
                && line_number > trailing_end
            {
                for (number, text) in pending_context.drain(..) {
                    output.push_grep_line(
                        &display_path,
                        number,
                        &text,
                        false,
                        &mut lines_truncated,
                    );
                    last_output_line = number;
                }
            }
        }
        for (number, text) in pending_context.drain(..) {
            output.push_grep_line(&display_path, number, &text, false, &mut lines_truncated);
            last_output_line = number;
        }
        let _ = last_output_line;
        if stop_search {
            break;
        }
    }

    if match_count == 0 {
        let mut notices = Vec::new();
        if walk_truncated {
            notices.push(format!(
                "search stopped after {MAX_SEARCH_WALK_ENTRIES} filesystem entries; narrow the path or glob"
            ));
        }
        if overlong_lines_skipped > 0 {
            notices.push(overlong_grep_lines_notice(overlong_lines_skipped));
        }
        if notices.is_empty() {
            return Ok(("No matches found".to_owned(), None));
        }
        return Ok((
            format!("No matches found\n\n[{}]", notices.join(". ")),
            None,
        ));
    }
    let (mut text, truncation) = output.finish();
    let byte_truncated = truncation.is_some();
    let mut notices = Vec::new();
    if match_limit_reached {
        notices.push(format!(
            "{effective_limit} matches limit reached. Use limit={} for more, or refine pattern",
            effective_limit.saturating_mul(2)
        ));
    }
    if byte_truncated {
        notices.push(format!(
            "{} limit reached",
            format_size(MAX_SEARCH_OUTPUT_BYTES)
        ));
    }
    if lines_truncated {
        notices.push(format!(
            "Some lines truncated to {MAX_GREP_LINE_CHARS} chars. Use read tool to see full lines"
        ));
    }
    if overlong_lines_skipped > 0 {
        notices.push(overlong_grep_lines_notice(overlong_lines_skipped));
    }
    if walk_truncated {
        notices.push(format!(
            "search stopped after {MAX_SEARCH_WALK_ENTRIES} filesystem entries; narrow the path or glob"
        ));
    }
    append_notices(&mut text, &notices);
    let mut details = json!({});
    if let Some(truncation) = truncation {
        details["truncation"] = truncation;
    }
    if match_limit_reached {
        details["matchLimitReached"] = json!(effective_limit);
    }
    if lines_truncated {
        details["linesTruncated"] = json!(true);
    }
    if overlong_lines_skipped > 0 {
        details["linesSkipped"] = json!(overlong_lines_skipped);
    }
    let details = (!details.as_object().is_some_and(serde_json::Map::is_empty)).then_some(details);
    Ok((text, details))
}

enum GrepLineRead {
    Eof,
    Line,
    Skipped,
}

fn overlong_grep_lines_notice(count: usize) -> String {
    format!("{count} line(s) exceeded the {MAX_GREP_LINE_BYTES}-byte scan limit and were skipped")
}

async fn read_grep_line<R>(
    reader: &mut R,
    line_buffer: &mut Vec<u8>,
    cancellation: &CancellationToken,
) -> Result<GrepLineRead>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    line_buffer.clear();
    let mut skipped = false;
    loop {
        let available = tokio::select! {
            _ = cancellation.cancelled() => bail!("Operation aborted"),
            result = reader.fill_buf() => result.context("read grep line")?,
        };
        if available.is_empty() {
            return Ok(if skipped {
                GrepLineRead::Skipped
            } else if line_buffer.is_empty() {
                GrepLineRead::Eof
            } else {
                GrepLineRead::Line
            });
        }

        let newline = available.iter().position(|byte| *byte == b'\n');
        let chunk_len = newline.map_or(available.len(), |index| index + 1);
        if !skipped && line_buffer.len().saturating_add(chunk_len) > MAX_GREP_LINE_BYTES {
            skipped = true;
            line_buffer.clear();
        }
        if !skipped {
            line_buffer.extend_from_slice(&available[..chunk_len]);
        }
        reader.consume(chunk_len);

        if newline.is_some() {
            return Ok(if skipped {
                GrepLineRead::Skipped
            } else {
                GrepLineRead::Line
            });
        }
    }
}

struct SearchGlob {
    matcher: GlobMatcher,
    match_basename: bool,
    negated: bool,
}

enum GrepWalkEvent {
    File {
        path: crate::tool_fs::ToolPath,
        display: String,
    },
    Skip,
    Finished {
        truncated: bool,
    },
}

fn compile_grep_glob(pattern: &str) -> Result<SearchGlob> {
    let (negated, raw_pattern) = pattern
        .strip_prefix('!')
        .map_or((false, pattern), |pattern| (true, pattern));
    let pattern = normalize_glob_pattern(raw_pattern);
    let match_basename = !pattern.contains('/');
    let matcher = GlobBuilder::new(&pattern)
        .literal_separator(true)
        .build()
        .context("invalid grep glob pattern")?
        .compile_matcher();
    Ok(SearchGlob {
        matcher,
        match_basename,
        negated,
    })
}

#[derive(Default)]
struct SearchOutput {
    lines: Vec<String>,
    total_bytes: usize,
    total_lines: usize,
    first_line_bytes: Option<usize>,
}

impl SearchOutput {
    fn push_grep_line(
        &mut self,
        path: &str,
        line_number: u64,
        text: &str,
        is_match: bool,
        lines_truncated: &mut bool,
    ) {
        let (text, truncated) = truncate_grep_line(text);
        *lines_truncated |= truncated;
        let separator = if is_match { ':' } else { '-' };
        self.push(format!("{path}{separator}{line_number}{separator} {text}"));
    }

    fn push(&mut self, line: String) {
        if self.total_lines == 0 {
            self.first_line_bytes = Some(line.len());
        }
        let separator_bytes = if self.lines.is_empty() { 0 } else { 1 };
        if self.total_bytes.saturating_sub(1) <= MAX_SEARCH_OUTPUT_BYTES {
            self.lines.push(line.clone());
        }
        self.total_bytes = self
            .total_bytes
            .saturating_add(line.len())
            .saturating_add(separator_bytes);
        self.total_lines = self.total_lines.saturating_add(1);
    }

    fn finish(self) -> (String, Option<Value>) {
        let total_bytes = self.total_bytes;
        let total_lines = self.total_lines;
        let first_line_exceeds_limit = self
            .first_line_bytes
            .is_some_and(|bytes| bytes > MAX_SEARCH_OUTPUT_BYTES);
        let mut text = self.lines.join("\n");
        let truncated = total_bytes > MAX_SEARCH_OUTPUT_BYTES;
        truncate_to_complete_lines(&mut text, MAX_SEARCH_OUTPUT_BYTES);
        let details = truncated.then(|| {
            json!({
                "truncated": true,
                "truncatedBy": "bytes",
                "totalLines": total_lines,
                "totalBytes": total_bytes,
                "outputLines": text.lines().count(),
                "outputBytes": text.len(),
                "content": text.clone(),
                "lastLinePartial": false,
                "firstLineExceedsLimit": first_line_exceeds_limit,
                "maxLines": 9_007_199_254_740_991_u64,
                "maxBytes": MAX_SEARCH_OUTPUT_BYTES,
            })
        });
        (text, details)
    }
}

fn truncate_grep_line(line: &str) -> (String, bool) {
    const SUFFIX: &str = "... [truncated]";
    if line
        .strip_suffix(SUFFIX)
        .is_some_and(|head| head.encode_utf16().count() == MAX_GREP_LINE_CHARS)
    {
        return (line.to_owned(), true);
    }
    let mut head = String::new();
    let mut units = 0;
    for ch in line.chars() {
        let char_units = ch.len_utf16();
        if units + char_units > MAX_GREP_LINE_CHARS {
            return (format!("{head}{SUFFIX}"), true);
        }
        units += char_units;
        head.push(ch);
    }
    (head, false)
}

fn validate_grep_fields(input: &Value) -> Result<()> {
    let object = input
        .as_object()
        .context("grep input must be a JSON object")?;
    const ALLOWED: &[&str] = &[
        "pattern",
        "path",
        "glob",
        "ignoreCase",
        "literal",
        "context",
        "limit",
    ];
    if let Some(field) = object
        .keys()
        .find(|field| !ALLOWED.contains(&field.as_str()))
    {
        bail!("unknown grep field {field:?}");
    }
    for name in ["pattern", "path", "glob"] {
        if let Some(value) = object.get(name)
            && !value.is_string()
        {
            bail!("grep field {name:?} must be a string");
        }
    }
    if !object.get("pattern").is_some_and(Value::is_string) {
        bail!("grep input requires string field \"pattern\"");
    }
    for name in ["ignoreCase", "literal"] {
        if let Some(value) = object.get(name)
            && !value.is_boolean()
        {
            bail!("grep field {name:?} must be a boolean");
        }
    }
    for name in ["context", "limit"] {
        if let Some(value) = object.get(name)
            && value.as_f64().is_none()
        {
            bail!("grep field {name:?} must be a number");
        }
    }
    Ok(())
}
