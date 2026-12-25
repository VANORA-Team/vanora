//! `read` tool: text and image file reads.

use super::{ensure_target_not_protected, format_size, number_arg, string_arg, truncation_details};
use crate::runtime::{
    CancellationToken,
    model::PiInputContent,
    tool_fs::{PathNotFound, ToolPath, ToolReadFile, ToolWorkspace},
};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, BufReader};

const MAX_READ_LINES: usize = 2_000;

const MAX_READ_OUTPUT_BYTES: usize = 50 * 1024;

const MAX_READ_IMAGE_SOURCE_BYTES: usize = 32 * 1024 * 1024;

pub(super) struct ReadFileOutput {
    pub(super) content: String,
    pub(super) content_blocks: Vec<PiInputContent>,
    pub(super) details: Option<Value>,
}

impl ReadFileOutput {
    fn text(content: String) -> Self {
        Self {
            content,
            content_blocks: Vec::new(),
            details: None,
        }
    }
}

pub(super) async fn read_file(
    input: &Value,
    workspace: &ToolWorkspace,
    model_image_resize: Option<&crate::runtime::ModelImageResizeOptions>,
    cancellation: &CancellationToken,
) -> Result<ReadFileOutput> {
    let path_arg = string_arg(input, "path")?;
    let path = workspace.resolve_for_read(path_arg).await?;
    ensure_target_not_protected(&path)?;
    workspace.check_target(path_arg, &path)?;
    let _path_guard = tokio::select! {
        _ = cancellation.cancelled() => bail!("Operation aborted"),
        guard = workspace.lock_path(&path) => guard,
    };
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }
    let offset = number_arg(input, "offset")?;
    let limit = number_arg(input, "limit")?;
    let start_line_raw = pi_read_start_line(offset);
    let start_line = pi_slice_start_index(start_line_raw);

    let file = match workspace.file_system.open_read(&path).await {
        Ok(file) => file,
        Err(error) => {
            let error = error.context(format!("open {} for reading", path.as_str()));
            return Err(explain_read_error(workspace, path_arg, &path, error).await);
        }
    };
    let mut file_size_at_open = file.size_at_open;
    let mut remaining = file.size_at_open;
    let mut reader = BufReader::with_capacity(64 * 1024, file.reader);
    let mut sniffed_bytes =
        read_file_prefix(&mut reader, &mut remaining, path.as_str(), cancellation).await?;
    if let Some(mime_type) =
        crate::runtime::tool_image::detect_supported_image_mime_type(&sniffed_bytes)
    {
        let (output, image_sha256) = read_image_file(
            reader,
            &sniffed_bytes,
            remaining,
            mime_type,
            model_image_resize,
            cancellation,
            workspace.has_read_tracking(),
        )
        .await?;
        if let Some(sha256) = image_sha256 {
            workspace.record_full_read(&path, sha256);
        }
        return Ok(output);
    }
    let editor_snapshot = workspace
        .editor_file_snapshot(&path, file_size_at_open, &sniffed_bytes, cancellation)
        .await?;
    if let Some(snapshot) = &editor_snapshot {
        let file = open_snapshot(snapshot);
        file_size_at_open = file.size_at_open;
        remaining = file_size_at_open;
        reader = BufReader::with_capacity(64 * 1024, file.reader);
        sniffed_bytes =
            read_file_prefix(&mut reader, &mut remaining, path.as_str(), cancellation).await?;
    }

    let track_reads = workspace.has_read_tracking();
    let (selection, total_file_lines, file_sha256) = if let Some(limit) =
        limit.filter(|limit| *limit < 0.0)
    {
        // Pi uses whole-file Array.slice semantics for negative limits. Count once, then reopen
        // and retain only the selected bounded prefix so large files stay streaming and cancellable.
        let mut count_selection = ReadSelection::new(0, u64::MAX);
        let first_digest = read_text_selection(
            &mut reader,
            &mut remaining,
            &sniffed_bytes,
            &mut count_selection,
            path.as_str(),
            cancellation,
            true,
        )
        .await?
        .expect("digest requested for negative-limit read");
        let total_file_lines = count_selection.total_file_lines();
        ensure_read_offset_in_bounds(offset, start_line_raw, total_file_lines)?;

        let end_line = pi_slice_end_index(
            (start_line_raw + limit).min(total_file_lines as f64),
            total_file_lines,
        );
        let reopened = if let Some(snapshot) = &editor_snapshot {
            open_snapshot(snapshot)
        } else {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => bail!("Operation aborted"),
                file = workspace.file_system.open_read(&path) => file,
            }
            .with_context(|| format!("reopen {} for bounded negative-limit read", path.as_str()))?
        };
        if reopened.size_at_open != file_size_at_open {
            bail!(
                "File changed while applying a negative read limit. The range no longer describes a consistent snapshot."
            );
        }
        let mut reopened_remaining = reopened.size_at_open;
        let mut reopened_reader = BufReader::with_capacity(64 * 1024, reopened.reader);
        let reopened_prefix = read_file_prefix(
            &mut reopened_reader,
            &mut reopened_remaining,
            path.as_str(),
            cancellation,
        )
        .await?;
        if crate::runtime::tool_image::detect_supported_image_mime_type(&reopened_prefix).is_some()
        {
            bail!(
                "File changed while applying a negative read limit. The range no longer describes a consistent snapshot."
            );
        }

        let mut selection = ReadSelection::new(start_line, end_line);
        let second_digest = read_text_selection(
            &mut reopened_reader,
            &mut reopened_remaining,
            &reopened_prefix,
            &mut selection,
            path.as_str(),
            cancellation,
            true,
        )
        .await?
        .expect("digest requested for negative-limit read");
        if second_digest != first_digest || selection.total_file_lines() != total_file_lines {
            bail!(
                "File changed while applying a negative read limit. The range no longer describes a consistent snapshot."
            );
        }
        (selection, total_file_lines, Some(second_digest))
    } else {
        let end_line = limit.map_or(u64::MAX, |limit| {
            pi_nonnegative_slice_end_index(start_line_raw + limit)
        });
        let mut selection = ReadSelection::new(start_line, end_line);
        let digest = read_text_selection(
            &mut reader,
            &mut remaining,
            &sniffed_bytes,
            &mut selection,
            path.as_str(),
            cancellation,
            track_reads,
        )
        .await?;
        let total_file_lines = selection.total_file_lines();
        ensure_read_offset_in_bounds(offset, start_line_raw, total_file_lines)?;
        (selection, total_file_lines, digest)
    };

    let truncation = selection.truncate();
    let start_line_display = start_line_raw + 1.0;

    if truncation.first_line_exceeds_limit {
        return Ok(ReadFileOutput {
            content: format!(
                "[Line {start_line_display} is {}, exceeds {} limit. This line cannot be returned by a line-range read.]",
                format_size(truncation.first_line_bytes),
                format_size(MAX_READ_OUTPUT_BYTES),
            ),
            content_blocks: Vec::new(),
            details: truncation_details(
                truncation.total_bytes,
                Some(truncation.total_lines as usize),
                "The full read result was not saved. The byte limit applies to a single line too.",
            ),
        });
    }

    if truncation.truncated {
        if let Some(sha256) = file_sha256 {
            let read_start = start_line as usize;
            let read_end = read_start.saturating_add(truncation.output_lines);
            workspace.record_read_range(
                &path,
                sha256,
                read_start,
                read_end,
                total_file_lines as usize,
                false,
            );
        }
        let end_line_display = start_line_display + truncation.output_lines as f64 - 1.0;
        let next_offset = end_line_display + 1.0;
        let notice = if truncation.by_lines {
            format!(
                "[Showing lines {start_line_display}-{end_line_display} of {total_file_lines}. Next offset={next_offset}.]"
            )
        } else {
            format!(
                "[Showing lines {start_line_display}-{end_line_display} of {total_file_lines} ({} limit). Next offset={next_offset}.]",
                format_size(MAX_READ_OUTPUT_BYTES)
            )
        };
        return Ok(ReadFileOutput {
            content: format!("{}\n\n{notice}", truncation.content),
            content_blocks: Vec::new(),
            details: truncation_details(
                truncation
                    .total_bytes
                    .saturating_sub(truncation.content.len()),
                Some(
                    truncation
                        .total_lines
                        .saturating_sub(truncation.output_lines as u64)
                        as usize,
                ),
                "The full read result was not saved. Additional offset/limit ranges can retrieve omitted content.",
            ),
        });
    }

    if let Some(limit) = limit {
        let user_limited_lines =
            (start_line_raw + limit).min(total_file_lines as f64) - start_line_raw;
        let user_end_line = start_line_raw + user_limited_lines;
        if user_end_line < total_file_lines as f64 {
            if let Some(sha256) = file_sha256 {
                let read_start = start_line as usize;
                let read_end = (user_end_line.max(start_line_raw).trunc() as usize)
                    .min(total_file_lines as usize);
                workspace.record_read_range(
                    &path,
                    sha256,
                    read_start,
                    read_end,
                    total_file_lines as usize,
                    false,
                );
            }
            let remaining = total_file_lines as f64 - user_end_line;
            let next_offset = user_end_line + 1.0;
            return Ok(ReadFileOutput::text(format!(
                "{}\n\n[{remaining} more lines in file. Next offset={next_offset}.]",
                truncation.content
            )));
        }
    }

    if let Some(sha256) = file_sha256 {
        let is_negative_limit = limit.is_some_and(|limit| limit < 0.0);
        let read_start = start_line as usize;
        let read_end = if is_negative_limit {
            read_start.saturating_add(truncation.output_lines)
        } else {
            total_file_lines as usize
        };
        let complete_file = !is_negative_limit && start_line == 0;
        workspace.record_read_range(
            &path,
            sha256,
            read_start,
            read_end,
            total_file_lines as usize,
            complete_file,
        );
    }

    Ok(ReadFileOutput::text(truncation.content))
}

/// Replace the error of a failed read with one the model can act on, when
/// `path`, which `input` resolved to, is a directory or does not exist.
pub(super) async fn explain_read_error(
    workspace: &ToolWorkspace,
    input: &str,
    path: &ToolPath,
    error: anyhow::Error,
) -> anyhow::Error {
    let files = &workspace.file_system;
    if matches!(files.is_directory(path).await, Ok(true)) {
        return anyhow::anyhow!(
            "{} is a directory, not a file. Use ls to list it.",
            files.display_path(&workspace.root, path)
        );
    }
    // An edit resolves its path for writing, which accepts a missing file.
    // Resolving it for reading applies the read rules and reports the absence.
    match files.resolve_existing(&workspace.root, input).await {
        Err(missing) if missing.is::<PathNotFound>() => missing,
        _ => error,
    }
}

fn open_snapshot(snapshot: &Arc<[u8]>) -> ToolReadFile {
    ToolReadFile {
        size_at_open: Some(snapshot.len() as u64),
        reader: Box::new(std::io::Cursor::new(Arc::clone(snapshot))),
    }
}

fn pi_read_start_line(offset: Option<f64>) -> f64 {
    match offset {
        Some(offset) if offset != 0.0 => (offset - 1.0).max(0.0),
        _ => 0.0,
    }
}

fn pi_slice_start_index(start_line: f64) -> u64 {
    start_line.trunc().max(0.0) as u64
}

fn pi_nonnegative_slice_end_index(end_line: f64) -> u64 {
    end_line.trunc().max(0.0) as u64
}

fn pi_slice_end_index(end_line: f64, total_file_lines: u64) -> u64 {
    let end_line = end_line.trunc();
    let total_file_lines = total_file_lines as f64;
    if end_line < 0.0 {
        (total_file_lines + end_line).max(0.0) as u64
    } else {
        end_line.min(total_file_lines).max(0.0) as u64
    }
}

fn ensure_read_offset_in_bounds(
    offset: Option<f64>,
    start_line: f64,
    total_file_lines: u64,
) -> Result<()> {
    if start_line >= total_file_lines as f64 {
        let offset = offset.map_or_else(|| "undefined".to_owned(), |offset| offset.to_string());
        bail!("Offset {offset} is beyond end of file ({total_file_lines} lines total)");
    }
    Ok(())
}

async fn read_file_prefix(
    reader: &mut BufReader<Box<dyn tokio::io::AsyncRead + Send + Unpin>>,
    remaining: &mut Option<u64>,
    path: &str,
    cancellation: &CancellationToken,
) -> Result<Vec<u8>> {
    let mut prefix = vec![0; crate::runtime::tool_image::IMAGE_TYPE_SNIFF_BYTES];
    let mut read = 0;
    while read < prefix.len() {
        let capacity = remaining
            .as_ref()
            .map(|remaining| (*remaining).min((prefix.len() - read) as u64) as usize)
            .unwrap_or(prefix.len() - read);
        if capacity == 0 {
            break;
        }
        let bytes_read = tokio::select! {
            biased;
            _ = cancellation.cancelled() => bail!("Operation aborted"),
            result = reader.read(&mut prefix[read..read + capacity]) => result,
        }
        .with_context(|| format!("read {path} image header"))?;
        if bytes_read == 0 {
            break;
        }
        read += bytes_read;
        if let Some(remaining) = remaining.as_mut() {
            *remaining = (*remaining).saturating_sub(bytes_read as u64);
        }
    }
    prefix.truncate(read);
    Ok(prefix)
}

async fn read_text_selection(
    reader: &mut BufReader<Box<dyn tokio::io::AsyncRead + Send + Unpin>>,
    remaining: &mut Option<u64>,
    prefix: &[u8],
    selection: &mut ReadSelection,
    path: &str,
    cancellation: &CancellationToken,
    verify_digest: bool,
) -> Result<Option<[u8; 32]>> {
    selection.push_bytes(prefix);
    let mut digest = verify_digest.then(Sha256::new);
    if let Some(digest) = &mut digest {
        digest.update(prefix);
    }
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let capacity = remaining
            .as_ref()
            .map(|remaining| (*remaining).min(buffer.len() as u64) as usize)
            .unwrap_or(buffer.len());
        if capacity == 0 {
            break;
        }
        let bytes_read = tokio::select! {
            biased;
            _ = cancellation.cancelled() => bail!("Operation aborted"),
            result = reader.read(&mut buffer[..capacity]) => result,
        }
        .with_context(|| format!("read {path} as UTF-8 text"))?;
        if bytes_read == 0 {
            break;
        }
        if let Some(remaining) = remaining.as_mut() {
            *remaining = (*remaining).saturating_sub(bytes_read as u64);
        }
        if let Some(digest) = &mut digest {
            digest.update(&buffer[..bytes_read]);
        }
        selection.push_bytes(&buffer[..bytes_read]);
    }
    selection.finish_eof();
    Ok(digest.map(|digest| digest.finalize().into()))
}

async fn read_image_file(
    mut reader: BufReader<Box<dyn tokio::io::AsyncRead + Send + Unpin>>,
    sniffed_bytes: &[u8],
    mut remaining: Option<u64>,
    mime_type: &str,
    model_image_resize: Option<&crate::runtime::ModelImageResizeOptions>,
    cancellation: &CancellationToken,
    track_digest: bool,
) -> Result<(ReadFileOutput, Option<[u8; 32]>)> {
    let mut bytes = Vec::with_capacity(sniffed_bytes.len().min(MAX_READ_IMAGE_SOURCE_BYTES));
    bytes.extend_from_slice(sniffed_bytes);
    if bytes.len() > MAX_READ_IMAGE_SOURCE_BYTES
        || remaining.is_some_and(|remaining| {
            (bytes.len() as u64).saturating_add(remaining) > MAX_READ_IMAGE_SOURCE_BYTES as u64
        })
    {
        return Ok((
            omitted_image_output(
                mime_type,
                "[Image omitted: source exceeds the 32 MiB read limit.]",
            ),
            None,
        ));
    }

    let mut buffer = vec![0; 64 * 1024];
    loop {
        if cancellation.is_cancelled() {
            bail!("Operation aborted");
        }
        let remaining_capacity = MAX_READ_IMAGE_SOURCE_BYTES + 1 - bytes.len();
        let read_capacity = remaining
            .map(|remaining| remaining.min(buffer.len() as u64) as usize)
            .unwrap_or(buffer.len())
            .min(remaining_capacity);
        if read_capacity == 0 {
            break;
        }
        let bytes_read = tokio::select! {
            biased;
            _ = cancellation.cancelled() => bail!("Operation aborted"),
            result = reader.read(&mut buffer[..read_capacity]) => result,
        }
        .context("read image file")?;
        if bytes_read == 0 {
            break;
        }
        if let Some(remaining) = &mut remaining {
            *remaining -= bytes_read as u64;
        }
        bytes.extend_from_slice(&buffer[..bytes_read]);
        if bytes.len() > MAX_READ_IMAGE_SOURCE_BYTES {
            return Ok((
                omitted_image_output(
                    mime_type,
                    "[Image omitted: source exceeds the 32 MiB read limit.]",
                ),
                None,
            ));
        }
    }

    let image_sha256: Option<[u8; 32]> = track_digest.then(|| Sha256::digest(&bytes).into());
    let mime_type = mime_type.to_owned();
    let worker_mime_type = mime_type.clone();
    let model_image_resize = model_image_resize.cloned();
    let processed = tokio::task::spawn_blocking(move || {
        crate::runtime::tool_image::process_image_with_options(
            &bytes,
            &worker_mime_type,
            model_image_resize.as_ref(),
        )
    })
    .await
    .context("image processing task failed")?;
    match processed {
        Ok(image) => {
            let mut text = format!("Read image file [{}]", image.mime_type);
            if !image.hints.is_empty() {
                text.push('\n');
                text.push_str(&image.hints.join("\n"));
            }
            Ok((
                ReadFileOutput {
                    content: text,
                    content_blocks: vec![PiInputContent::Image(
                        crate::runtime::model::PiImageContent {
                            data: image.data,
                            mime_type: image.mime_type,
                        },
                    )],
                    details: None,
                },
                image_sha256,
            ))
        }
        Err(_) => Ok((
            omitted_image_output(
                &mime_type,
                "[Image omitted: could not be converted to a supported inline image format.]",
            ),
            None,
        )),
    }
}

fn omitted_image_output(mime_type: &str, message: &str) -> ReadFileOutput {
    ReadFileOutput::text(format!("Read image file [{mime_type}]\n{message}"))
}

struct ReadTruncation {
    content: String,
    truncated: bool,
    by_lines: bool,
    output_lines: usize,
    total_lines: u64,
    total_bytes: usize,
    first_line_exceeds_limit: bool,
    first_line_bytes: usize,
}

struct ReadSelection {
    start_line: u64,
    end_line: u64,
    file_line: u64,
    selected_line_count: u64,
    selected_bytes: usize,
    last_selected_line_empty: bool,
    first_line_bytes: usize,
    stored_lines: Vec<String>,
    stored_bytes: usize,
    storage_stopped: bool,
    line_raw: Vec<u8>,
    line_raw_bytes: usize,
    line_utf8: LossyUtf8Length,
}

impl ReadSelection {
    fn new(start_line: u64, end_line: u64) -> Self {
        Self {
            start_line,
            end_line,
            file_line: 0,
            selected_line_count: 0,
            selected_bytes: 0,
            last_selected_line_empty: true,
            first_line_bytes: 0,
            stored_lines: Vec::new(),
            stored_bytes: 0,
            storage_stopped: false,
            line_raw: Vec::new(),
            line_raw_bytes: 0,
            line_utf8: LossyUtf8Length::default(),
        }
    }

    fn current_line_is_selected(&self) -> bool {
        self.file_line >= self.start_line && self.file_line < self.end_line
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        let mut start = 0;
        for (index, byte) in bytes.iter().enumerate() {
            if *byte == b'\n' {
                self.push_line_part(&bytes[start..index]);
                self.finish_line();
                start = index + 1;
            }
        }
        self.push_line_part(&bytes[start..]);
    }

    fn push_line_part(&mut self, bytes: &[u8]) {
        if !self.current_line_is_selected() || bytes.is_empty() {
            return;
        }

        self.line_raw_bytes = self.line_raw_bytes.saturating_add(bytes.len());
        self.line_utf8.push(bytes);
        if self.storage_stopped {
            return;
        }
        if self.line_raw_bytes <= MAX_READ_OUTPUT_BYTES {
            self.line_raw.extend_from_slice(bytes);
        } else {
            // Lossy UTF-8 conversion never makes a line shorter in bytes than its input. Once the
            // raw line exceeds the output cap, retain only its measured length.
            self.line_raw.clear();
            self.storage_stopped = true;
        }
    }

    fn finish_line(&mut self) {
        if self.current_line_is_selected() {
            let line_bytes = self.line_utf8.finish();
            let separator_bytes = usize::from(self.selected_line_count > 0);
            self.selected_bytes = self
                .selected_bytes
                .saturating_add(line_bytes)
                .saturating_add(separator_bytes);
            if self.selected_line_count == 0 {
                self.first_line_bytes = line_bytes;
            }
            self.selected_line_count = self.selected_line_count.saturating_add(1);
            self.last_selected_line_empty = line_bytes == 0;

            if !self.storage_stopped {
                if line_bytes <= MAX_READ_OUTPUT_BYTES
                    && self.stored_lines.len() < MAX_READ_LINES + 1
                {
                    let line = String::from_utf8_lossy(&self.line_raw).into_owned();
                    self.stored_bytes = self
                        .stored_bytes
                        .saturating_add(line_bytes)
                        .saturating_add(separator_bytes);
                    self.stored_lines.push(line);
                    if self.stored_bytes > MAX_READ_OUTPUT_BYTES {
                        self.storage_stopped = true;
                    }
                } else {
                    self.storage_stopped = true;
                }
            }
        }

        self.file_line = self.file_line.saturating_add(1);
        self.line_raw.clear();
        self.line_raw_bytes = 0;
        self.line_utf8 = LossyUtf8Length::default();
    }

    fn finish_eof(&mut self) {
        // split('\n') always has a final item, including for an empty file or a trailing newline.
        self.finish_line();
    }

    fn total_file_lines(&self) -> u64 {
        self.file_line
    }

    fn truncate(self) -> ReadTruncation {
        // splitLinesForCounting treats empty text as zero lines and omits only the trailing empty
        // item when counting. The content itself retains its final newline when untruncated.
        let counted_lines = if self.selected_bytes == 0 {
            0
        } else {
            self.selected_line_count - u64::from(self.last_selected_line_empty)
        };
        let truncated =
            counted_lines > MAX_READ_LINES as u64 || self.selected_bytes > MAX_READ_OUTPUT_BYTES;
        if !truncated {
            return ReadTruncation {
                content: self.stored_lines.join("\n"),
                truncated: false,
                by_lines: false,
                output_lines: counted_lines as usize,
                total_lines: counted_lines,
                total_bytes: self.selected_bytes,
                first_line_exceeds_limit: false,
                first_line_bytes: 0,
            };
        }

        if self.first_line_bytes > MAX_READ_OUTPUT_BYTES {
            return ReadTruncation {
                content: String::new(),
                truncated: true,
                by_lines: false,
                output_lines: 0,
                total_lines: counted_lines,
                total_bytes: self.selected_bytes,
                first_line_exceeds_limit: true,
                first_line_bytes: self.first_line_bytes,
            };
        }

        let stored_is_complete = self.stored_lines.len() as u64 == self.selected_line_count;
        let mut lines = self.stored_lines;
        if stored_is_complete && self.selected_bytes > 0 && self.last_selected_line_empty {
            lines.pop();
        }

        let mut output_lines = Vec::new();
        let mut output_bytes = 0usize;
        let mut by_lines = true;
        for (index, line) in lines.iter().enumerate().take(MAX_READ_LINES) {
            let line_bytes = line.len().saturating_add(usize::from(index > 0));
            if output_bytes.saturating_add(line_bytes) > MAX_READ_OUTPUT_BYTES {
                by_lines = false;
                break;
            }
            output_lines.push(line.as_str());
            output_bytes = output_bytes.saturating_add(line_bytes);
        }
        if by_lines && output_lines.len() < MAX_READ_LINES && (lines.len() as u64) < counted_lines {
            // The omitted next line was too large to retain, so the byte cap ended the output.
            by_lines = false;
        }

        ReadTruncation {
            content: output_lines.join("\n"),
            truncated: true,
            by_lines,
            output_lines: output_lines.len(),
            total_lines: counted_lines,
            total_bytes: self.selected_bytes,
            first_line_exceeds_limit: false,
            first_line_bytes: self.first_line_bytes,
        }
    }
}

#[derive(Default)]
struct LossyUtf8Length {
    bytes: usize,
    pending: Vec<u8>,
}

impl LossyUtf8Length {
    fn push(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }

        let mut input = Vec::with_capacity(self.pending.len().saturating_add(bytes.len()));
        input.extend_from_slice(&self.pending);
        input.extend_from_slice(bytes);
        self.pending.clear();

        let mut offset = 0;
        while offset < input.len() {
            match std::str::from_utf8(&input[offset..]) {
                Ok(valid) => {
                    self.bytes = self.bytes.saturating_add(valid.len());
                    break;
                }
                Err(error) => {
                    let valid_bytes = error.valid_up_to();
                    self.bytes = self.bytes.saturating_add(valid_bytes);
                    offset += valid_bytes;
                    match error.error_len() {
                        Some(invalid_bytes) => {
                            self.bytes = self.bytes.saturating_add('\u{fffd}'.len_utf8());
                            offset += invalid_bytes;
                        }
                        None => {
                            self.pending.extend_from_slice(&input[offset..]);
                            break;
                        }
                    }
                }
            }
        }
    }

    fn finish(&mut self) -> usize {
        if !self.pending.is_empty() {
            self.bytes = self.bytes.saturating_add('\u{fffd}'.len_utf8());
            self.pending.clear();
        }
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn chunked_reads_promote_full_read_and_single_oversized_line_is_not_recorded()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("lines.txt");
        let content = "line1\nline2\nline3\nline4";
        std::fs::write(&file, content)?;
        let digest: [u8; 32] = Sha256::digest(content.as_bytes()).into();

        let workspace = ToolWorkspace::local(dir.path())?.with_read_tracking();
        let resolved = workspace.resolve_for_read("lines.txt").await?;
        let cancellation = CancellationToken::new();

        // First half only: partial read blocks full overwrite.
        read_file(
            &json!({"path": "lines.txt", "offset": 1, "limit": 2}),
            &workspace,
            None,
            &cancellation,
        )
        .await?;
        assert!(workspace.check_full_overwrite(&resolved, digest).is_err());

        // Second half completes coverage of the whole file and promotes full_read.
        read_file(
            &json!({"path": "lines.txt", "offset": 3, "limit": 2}),
            &workspace,
            None,
            &cancellation,
        )
        .await?;
        workspace.check_full_overwrite(&resolved, digest)?;

        // Single line exceeding MAX_READ_OUTPUT_BYTES must not be recorded as read.
        let huge = dir.path().join("huge.txt");
        let huge_content = "x".repeat(MAX_READ_OUTPUT_BYTES + 128);
        std::fs::write(&huge, &huge_content)?;
        let huge_digest: [u8; 32] = Sha256::digest(huge_content.as_bytes()).into();
        let huge_resolved = workspace.resolve_for_read("huge.txt").await?;
        let output = read_file(
            &json!({"path": "huge.txt"}),
            &workspace,
            None,
            &cancellation,
        )
        .await?;
        assert!(output.content.contains("exceeds"), "{}", output.content);
        assert!(
            workspace
                .check_targeted_edit(&huge_resolved, huge_digest)
                .is_err()
        );
        Ok(())
    }
}
