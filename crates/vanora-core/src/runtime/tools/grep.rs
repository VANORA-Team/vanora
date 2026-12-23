//! `grep` tool: regular expression and literal content search.

use super::{
    MAX_SEARCH_OUTPUT_BYTES, MAX_SEARCH_WALK_ENTRIES, append_notices, format_size,
    normalize_glob_pattern, number_arg, string_arg, truncate_to_complete_lines,
    unreadable_entries_notice,
};
use crate::runtime::{
    CancellationToken,
    permissions::is_protected_path,
    tool_fs::{ToolPath, ToolWalkStreamEvent, ToolWorkspace},
};
use anyhow::{Context, Result, bail};
use futures_util::{StreamExt, stream, stream::BoxStream};
use globset::{GlobBuilder, GlobMatcher};
use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};
use std::{collections::VecDeque, path::Path};
use tokio::io::{AsyncBufReadExt, BufReader};

const MAX_GREP_LINE_CHARS: usize = 500;

pub(super) const MAX_GREP_LINE_BYTES: usize = 1024 * 1024;

/// Read buffer for scanning a file. Larger than the usual 8 KiB so a scan makes
/// fewer reads; for the async backend each read is a blocking-pool round trip.
const GREP_READ_BUFFER_BYTES: usize = 64 * 1024;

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
    // The policy sees only the request string, so a symlink such as
    // `evil -> .git/config` reaches protected metadata after resolution. A
    // search reports no matches rather than reading it, like a protected file
    // found during a walk.
    if is_protected_path(Path::new(search_path.as_str())) {
        return Ok(("No matches found".to_owned(), None));
    }
    workspace.check_target(input_path, &search_path)?;
    let path_is_directory = workspace.file_system.is_directory(&search_path).await?;
    let mut walk_truncated = false;
    let mut unreadable = 0usize;
    let mut withheld = 0usize;
    let mut files: BoxStream<'_, Result<GrepWalkEvent>> = if path_is_directory {
        let glob = glob.as_ref();
        let walk = workspace.file_system.walk_entries_stream(
            &search_path,
            MAX_SEARCH_WALK_ENTRIES,
            cancellation,
        );
        Box::pin(walk.map(move |event| {
            event.map(|event| match event {
                // The walk starts at the canonical search root and never
                // follows symlinks, so an entry's path carries the real
                // components: protected `.git` metadata shows up here even
                // when it was reached through an alias. Skip it instead of
                // reading it.
                ToolWalkStreamEvent::Entry(entry)
                    if !entry.is_directory
                        && !entry.is_symlink
                        && !is_protected_path(Path::new(entry.path.as_str())) =>
                {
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
                        // The glob matches below the search folder, but results
                        // are spelled for the other file tools, which resolve
                        // paths from the working directory.
                        GrepWalkEvent::File {
                            display: workspace
                                .file_system
                                .display_path(&workspace.root, &entry.path),
                            path: entry.path,
                        }
                    } else {
                        GrepWalkEvent::Skip
                    }
                }
                ToolWalkStreamEvent::Entry(_) => GrepWalkEvent::Skip,
                ToolWalkStreamEvent::Finished {
                    truncated,
                    unreadable,
                } => GrepWalkEvent::Finished {
                    truncated,
                    unreadable,
                },
            })
        }))
    } else {
        let display = workspace
            .file_system
            .display_path(&workspace.root, &search_path);
        let basename = display.rsplit(['/', '\\']).next().unwrap_or(&display);
        let event = if glob
            .as_ref()
            .is_some_and(|glob| glob.matcher.is_match(basename) == glob.negated)
        {
            GrepWalkEvent::Skip
        } else {
            GrepWalkEvent::File {
                path: search_path,
                display,
            }
        };
        Box::pin(stream::iter(vec![
            Ok(event),
            Ok(GrepWalkEvent::Finished {
                truncated: false,
                unreadable: 0,
            }),
        ]))
    };
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }

    let mut search = GrepSearch {
        matcher,
        context,
        effective_limit,
        output: SearchOutput::default(),
        match_count: 0,
        match_limit_reached: false,
        lines_truncated: false,
        overlong_lines_skipped: 0,
        last_match_path: String::new(),
        last_match_trailing_end: 0,
    };

    while let Some(event) = files.next().await {
        let (file_path, display_path) = match event? {
            GrepWalkEvent::File { path, display } => (path, display),
            GrepWalkEvent::Skip => continue,
            GrepWalkEvent::Finished {
                truncated,
                unreadable: skipped,
            } => {
                walk_truncated = truncated;
                unreadable += skipped;
                break;
            }
        };
        if cancellation.is_cancelled() {
            bail!("Operation aborted");
        }
        if path_is_directory && workspace.check_target(input_path, &file_path).is_err() {
            withheld += 1;
            continue;
        }
        let _path_guard = tokio::select! {
            _ = cancellation.cancelled() => bail!("Operation aborted"),
            guard = workspace.lock_path(&file_path) => guard,
        };
        if cancellation.is_cancelled() {
            bail!("Operation aborted");
        }
        let outcome = match workspace.file_system.local_path(&file_path) {
            Some(local_path) => {
                // Scan a native file on the blocking pool with std I/O: one
                // handoff per file instead of one per buffered async read. The
                // search state moves to the worker and back with the result.
                let task_cancellation = cancellation.clone();
                let mut task = tokio::task::spawn_blocking(move || {
                    let outcome =
                        search.search_local_file(&local_path, &display_path, &task_cancellation);
                    (search, outcome)
                });
                let (returned, outcome) = tokio::select! {
                    _ = cancellation.cancelled() => bail!("Operation aborted"),
                    joined = &mut task => joined.context("grep search task failed")?,
                };
                search = returned;
                outcome
            }
            None => {
                search
                    .search_streamed_file(workspace, &file_path, &display_path, cancellation)
                    .await
            }
        };
        match outcome {
            Ok(GrepFileOutcome::Continue) => {}
            Ok(GrepFileOutcome::Stop) => break,
            // One file of many can be locked by another program or belong to
            // another user. The others still have their matches.
            Err(_) if path_is_directory && !cancellation.is_cancelled() => unreadable += 1,
            Err(error) => return Err(error),
        }
    }

    let GrepSearch {
        output,
        match_count,
        match_limit_reached,
        lines_truncated,
        overlong_lines_skipped,
        ..
    } = search;
    let mut unsearched = Vec::new();
    if unreadable > 0 {
        unsearched.push(unreadable_entries_notice(unreadable));
    }
    if withheld > 0 {
        unsearched.push(format!(
            "{withheld} file(s) were left out because a permission rule covers them"
        ));
    }
    if match_count == 0 {
        let mut notices = Vec::new();
        if walk_truncated {
            notices.push(format!(
                "search stopped after {MAX_SEARCH_WALK_ENTRIES} filesystem entries"
            ));
        }
        if overlong_lines_skipped > 0 {
            notices.push(overlong_grep_lines_notice(overlong_lines_skipped));
        }
        notices.append(&mut unsearched);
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
        notices.push(format!("{effective_limit} matches limit reached"));
    }
    if byte_truncated {
        notices.push(format!(
            "{} limit reached",
            format_size(MAX_SEARCH_OUTPUT_BYTES)
        ));
    }
    if lines_truncated {
        notices.push(format!(
            "Some lines truncated to {MAX_GREP_LINE_CHARS} chars. The file contains the original lines"
        ));
    }
    if overlong_lines_skipped > 0 {
        notices.push(overlong_grep_lines_notice(overlong_lines_skipped));
    }
    if walk_truncated {
        notices.push(format!(
            "search stopped after {MAX_SEARCH_WALK_ENTRIES} filesystem entries"
        ));
    }
    notices.append(&mut unsearched);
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

/// Blocking counterpart of [`read_grep_line`] for files scanned with std I/O.
fn read_grep_line_blocking(
    reader: &mut impl std::io::BufRead,
    line_buffer: &mut Vec<u8>,
    cancellation: &CancellationToken,
) -> Result<GrepLineRead> {
    line_buffer.clear();
    let mut skipped = false;
    loop {
        // An overlong line can span many reads; stay responsive to abort.
        if cancellation.is_cancelled() {
            bail!("Operation aborted");
        }
        let available = reader.fill_buf().context("read grep line")?;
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

/// Search state that spans files: the output so far and the limits that end
/// the search.
struct GrepSearch {
    matcher: Regex,
    context: usize,
    effective_limit: usize,
    output: SearchOutput,
    match_count: usize,
    match_limit_reached: bool,
    lines_truncated: bool,
    overlong_lines_skipped: usize,
    last_match_path: String,
    last_match_trailing_end: u64,
}

/// Whether the search goes on to the next file.
enum GrepFileOutcome {
    Continue,
    Stop,
}

/// What the scan of a file does after one line.
enum GrepLineStep {
    Next,
    /// The trailing context of the last counted match is complete: flush the
    /// file's pending context, then stop the search.
    Finish,
    /// A match past the limit fell outside any trailing context: stop the
    /// search without flushing pending context.
    Abandon,
}

/// Line state for the file being scanned. Context lines are kept as raw bytes
/// and decoded only if they are output.
struct GrepFileScan<'a> {
    display_path: &'a str,
    line_number: u64,
    last_output_line: u64,
    trailing_end: u64,
    before_context: VecDeque<(u64, Vec<u8>)>,
    pending_context: Vec<(u64, Vec<u8>)>,
    confirming_context: bool,
}

impl<'a> GrepFileScan<'a> {
    fn new(display_path: &'a str) -> Self {
        Self {
            display_path,
            line_number: 0,
            last_output_line: 0,
            trailing_end: 0,
            before_context: VecDeque::new(),
            pending_context: Vec::new(),
            confirming_context: false,
        }
    }
}

impl GrepSearch {
    /// Scan a native file with blocking std I/O. Callers run this on the
    /// blocking pool.
    fn search_local_file(
        &mut self,
        path: &Path,
        display_path: &str,
        cancellation: &CancellationToken,
    ) -> Result<GrepFileOutcome> {
        use std::io::BufRead;

        // Match the errors of the local backend's `open_read`, which this
        // replaces for native paths.
        // Opening a named pipe blocks until a writer appears, so refuse it
        // before the open the same way the local backend does.
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt as _;
            if let Ok(metadata) = std::fs::metadata(path)
                && metadata.file_type().is_fifo()
            {
                return Err(anyhow::anyhow!(
                    "read target is a named pipe: {}",
                    path.display()
                ))
                .with_context(|| format!("read {display_path}"));
            }
        }
        let file = std::fs::File::open(path)
            .with_context(|| format!("open {} as UTF-8 text", path.display()))
            .with_context(|| format!("read {display_path}"))?;
        file.metadata()
            .with_context(|| format!("inspect {}", path.display()))
            .with_context(|| format!("read {display_path}"))?;
        let mut reader = std::io::BufReader::with_capacity(GREP_READ_BUFFER_BYTES, file);
        let is_binary = reader
            .fill_buf()
            .with_context(|| format!("read {display_path}"))?
            .iter()
            .take(1024)
            .any(|byte| *byte == 0);
        if is_binary {
            return Ok(GrepFileOutcome::Continue);
        }
        let mut file_scan = GrepFileScan::new(display_path);
        let mut line_buffer = Vec::new();
        loop {
            if cancellation.is_cancelled() {
                bail!("Operation aborted");
            }
            match read_grep_line_blocking(&mut reader, &mut line_buffer, cancellation)
                .with_context(|| format!("read {display_path}"))?
            {
                GrepLineRead::Eof => break,
                GrepLineRead::Line => {}
                GrepLineRead::Skipped => {
                    self.skip_line(&mut file_scan);
                    continue;
                }
            }
            match self.scan_line(&mut file_scan, &mut line_buffer) {
                GrepLineStep::Next => {}
                GrepLineStep::Finish => {
                    self.flush_pending(&mut file_scan);
                    return Ok(GrepFileOutcome::Stop);
                }
                GrepLineStep::Abandon => return Ok(GrepFileOutcome::Stop),
            }
        }
        self.flush_pending(&mut file_scan);
        Ok(GrepFileOutcome::Continue)
    }

    /// Scan a file through the workspace backend's async reader, for backends
    /// without native paths.
    async fn search_streamed_file(
        &mut self,
        workspace: &ToolWorkspace,
        path: &ToolPath,
        display_path: &str,
        cancellation: &CancellationToken,
    ) -> Result<GrepFileOutcome> {
        let file = workspace
            .file_system
            .open_read(path)
            .await
            .with_context(|| format!("read {display_path}"))?;
        let mut reader = BufReader::with_capacity(GREP_READ_BUFFER_BYTES, file.reader);
        let is_binary = reader
            .fill_buf()
            .await
            .with_context(|| format!("read {display_path}"))?
            .iter()
            .take(1024)
            .any(|byte| *byte == 0);
        if is_binary {
            return Ok(GrepFileOutcome::Continue);
        }
        let mut file_scan = GrepFileScan::new(display_path);
        let mut line_buffer = Vec::new();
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
                    self.skip_line(&mut file_scan);
                    continue;
                }
            }
            match self.scan_line(&mut file_scan, &mut line_buffer) {
                GrepLineStep::Next => {}
                GrepLineStep::Finish => {
                    self.flush_pending(&mut file_scan);
                    return Ok(GrepFileOutcome::Stop);
                }
                GrepLineStep::Abandon => return Ok(GrepFileOutcome::Stop),
            }
        }
        self.flush_pending(&mut file_scan);
        Ok(GrepFileOutcome::Continue)
    }

    fn skip_line(&mut self, file: &mut GrepFileScan<'_>) {
        file.line_number = file.line_number.saturating_add(1);
        self.overlong_lines_skipped = self.overlong_lines_skipped.saturating_add(1);
    }

    fn push_line(&mut self, path: &str, line_number: u64, text: &str, is_match: bool) {
        self.output
            .push_grep_line(path, line_number, text, is_match, &mut self.lines_truncated);
    }

    /// The text recorded for a context line: the line truncated for display,
    /// or nothing when no context was requested.
    fn context_text(&self, line: &[u8]) -> String {
        if self.context > 0 {
            truncate_grep_line(&String::from_utf8_lossy(line)).0
        } else {
            String::new()
        }
    }

    fn flush_pending(&mut self, file: &mut GrepFileScan<'_>) {
        for (number, line) in file.pending_context.drain(..) {
            let text = self.context_text(&line);
            self.push_line(file.display_path, number, &text, false);
            file.last_output_line = number;
        }
    }

    /// Process one line read from the file, without its trailing newline
    /// stripped yet.
    fn scan_line(
        &mut self,
        file: &mut GrepFileScan<'_>,
        line_buffer: &mut Vec<u8>,
    ) -> GrepLineStep {
        file.line_number = file.line_number.saturating_add(1);
        if line_buffer.last() == Some(&b'\n') {
            line_buffer.pop();
            if line_buffer.last() == Some(&b'\r') {
                line_buffer.pop();
            }
        }
        let bytes: &[u8] = line_buffer;
        // Valid UTF-8 is matched in place; only an invalid line is copied
        // with replacement characters, as the matcher has always seen it.
        let line = String::from_utf8_lossy(bytes);
        let is_match = self.matcher.is_match(&line);
        let line_number = file.line_number;
        let display_path = file.display_path;

        if file.confirming_context {
            self.push_line(display_path, line_number, &line, false);
            file.last_output_line = line_number;
            if line_number >= self.last_match_trailing_end {
                return GrepLineStep::Finish;
            }
            return GrepLineStep::Next;
        }

        if self.match_count >= self.effective_limit && is_match {
            self.match_limit_reached = true;
            if display_path == self.last_match_path && line_number <= file.trailing_end {
                self.flush_pending(file);
                if line_number > file.last_output_line {
                    let text = self.context_text(bytes);
                    self.push_line(display_path, line_number, &text, false);
                    file.last_output_line = line_number;
                }
                file.confirming_context = true;
                if line_number >= self.last_match_trailing_end {
                    return GrepLineStep::Finish;
                }
                return GrepLineStep::Next;
            }
            return GrepLineStep::Abandon;
        }

        if is_match {
            self.flush_pending(file);
            if self.context > 0 {
                for (number, context_line) in &file.before_context {
                    if *number > file.last_output_line && *number < line_number {
                        let text = self.context_text(context_line);
                        self.push_line(display_path, *number, &text, false);
                        file.last_output_line = *number;
                    }
                }
            }
            self.push_line(display_path, line_number, &line, true);
            file.last_output_line = line_number;
            self.match_count += 1;
            file.trailing_end = line_number.saturating_add(self.context as u64);
            self.last_match_path.clear();
            self.last_match_path.push_str(display_path);
            self.last_match_trailing_end = file.trailing_end;
        } else if self.match_count > 0
            && display_path == self.last_match_path
            && line_number <= file.trailing_end
        {
            file.pending_context.push((line_number, bytes.to_vec()));
        } else if !file.pending_context.is_empty() {
            self.flush_pending(file);
        }

        if self.context > 0 {
            // Reuse the evicted line's buffer, so a steady scan with context
            // does not allocate per line.
            let mut slot = if file.before_context.len() >= self.context {
                file.before_context
                    .pop_front()
                    .map(|(_, evicted)| evicted)
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            slot.clear();
            slot.extend_from_slice(bytes);
            file.before_context.push_back((line_number, slot));
        }
        if self.match_count >= self.effective_limit
            && display_path == self.last_match_path
            && line_number > file.trailing_end
        {
            self.flush_pending(file);
        }
        GrepLineStep::Next
    }
}

struct SearchGlob {
    matcher: GlobMatcher,
    match_basename: bool,
    negated: bool,
}

enum GrepWalkEvent {
    File {
        path: crate::runtime::tool_fs::ToolPath,
        display: String,
    },
    Skip,
    Finished {
        truncated: bool,
        unreadable: usize,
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

#[cfg(test)]
mod tests {
    use super::*;

    async fn grep_file(contents: &[u8], input: Value) -> Result<(String, Option<Value>)> {
        let directory = tempfile::tempdir()?;
        std::fs::write(directory.path().join("f.txt"), contents)?;
        let workspace = ToolWorkspace::local(directory.path())?;
        grep_files(&input, &workspace, &CancellationToken::new()).await
    }

    #[tokio::test]
    async fn context_lines_surround_each_match_once() -> Result<()> {
        let contents = b"alpha\nneedle one\nbeta\ngamma\ndelta\nneedle two\nepsilon\n";

        let (content, details) = grep_file(
            contents,
            json!({"pattern": "needle", "path": "f.txt", "context": 1}),
        )
        .await?;

        assert_eq!(
            content.matches("needle one").count(),
            1,
            "the first hit should appear once: {content}"
        );
        assert_eq!(
            content.matches("needle two").count(),
            1,
            "the second hit should appear once: {content}"
        );
        for line in ["alpha", "beta", "delta", "epsilon"] {
            assert_eq!(
                content.matches(line).count(),
                1,
                "context line {line:?} should appear once: {content}"
            );
        }
        assert!(details.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn a_match_past_the_limit_inside_trailing_context_is_shown_as_context() -> Result<()> {
        let contents = b"needle a\nneedle b\nafter\n";

        let (content, details) = grep_file(
            contents,
            json!({"pattern": "needle", "path": "f.txt", "context": 1, "limit": 1}),
        )
        .await?;

        assert_eq!(details, Some(json!({"matchLimitReached": 1})));
        let past_limit = content
            .lines()
            .find(|line| line.contains("needle b"))
            .expect("the hit past the limit should still be shown as context");
        assert!(
            !past_limit.starts_with("f.txt:"),
            "a hit past the limit must not be reported as a match: {content}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn invalid_utf8_is_matched_as_replacement_characters() -> Result<()> {
        let (content, _) =
            grep_file(b"ab\xffcd\n", json!({"pattern": "b.c", "path": "f.txt"})).await?;

        assert!(
            content.contains("ab\u{fffd}cd"),
            "the lossily decoded line should be reported: {content}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn binary_files_are_skipped() -> Result<()> {
        let (content, details) = grep_file(
            b"needle\0binary\n",
            json!({"pattern": "needle", "path": "f.txt"}),
        )
        .await?;

        assert!(
            !content.contains("needle"),
            "a binary file must not report its matches: {content}"
        );
        assert!(details.is_none());
        Ok(())
    }
}
