//! Platform-neutral rendering of one agent run and text chunking.

use std::time::Duration;

use crate::im::channel::{Button, Capabilities, Document, LengthUnit, measure_text};
use serde_json::Value;

/// Shown as soon as a run starts on a platform that cannot edit messages.
pub const PLACEHOLDER: &str = "…";

/// Streaming edits are paced at least this slowly even when a platform allows more.
pub const MIN_EDIT_INTERVAL_MS: u64 = 800;

/// Number of tool status lines a rendered message keeps.
pub const MAX_TOOL_LINES: usize = 3;

/// The interval between two streaming edits of the same run.
pub fn edit_interval(capabilities: &Capabilities) -> Duration {
    Duration::from_millis(capabilities.edit.min_interval_ms.max(MIN_EDIT_INTERVAL_MS))
}

/// Split markdown into documents that respect the adapter's text limit.
///
/// Buttons are attached to the last chunk only, because earlier chunks are
/// edited while the run streams.
pub fn chunk_document(
    markdown: &str,
    capabilities: &Capabilities,
    buttons: Vec<Vec<Button>>,
) -> Vec<Document> {
    let mut documents = text_documents(
        markdown,
        capabilities.text.length_unit,
        capabilities.text.max_len,
    );
    let rows = bounded_button_rows(capabilities, buttons);
    if !rows.is_empty()
        && let Some(last) = documents.last_mut()
    {
        last.buttons = rows;
    }
    documents
}

fn text_documents(markdown: &str, unit: LengthUnit, max_len: usize) -> Vec<Document> {
    let markdown = if markdown.is_empty() {
        PLACEHOLDER
    } else {
        markdown
    };
    chunk_markdown(markdown, unit, max_len)
        .into_iter()
        .map(|markdown| Document {
            markdown,
            buttons: Vec::new(),
            attachments: Vec::new(),
        })
        .collect()
}

/// Drop button rows the adapter cannot carry.
pub fn bounded_button_rows(
    capabilities: &Capabilities,
    rows: Vec<Vec<Button>>,
) -> Vec<Vec<Button>> {
    if !capabilities.buttons.supported {
        return Vec::new();
    }
    let max_rows = capabilities.buttons.max_rows;
    let max_per_row = capabilities.buttons.max_per_row;
    let max_bytes = capabilities.buttons.callback_data_max_bytes;
    rows.into_iter()
        .take(max_rows)
        .map(|row| row.into_iter().take(max_per_row).collect::<Vec<_>>())
        .filter(|row| {
            !row.is_empty()
                && row
                    .iter()
                    .all(|button| button.value.len() <= max_bytes && !button.text.trim().is_empty())
        })
        .collect()
}

/// One block of markdown: a paragraph, or a fenced code block without markers.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Block {
    lines: Vec<String>,
    /// Opening fence line such as ```` ```rust ```` for fenced blocks.
    fence: Option<String>,
}

/// Chunk markdown at paragraph and code-fence boundaries within a text limit.
///
/// Chunks repeat fence markers when the limit leaves room for the body.
/// If the markers themselves would prevent delivery, the literal block is
/// split at scalar boundaries. A scalar larger than a whole message becomes `?`.
pub fn chunk_markdown(markdown: &str, unit: LengthUnit, max_len: usize) -> Vec<String> {
    if markdown.is_empty() {
        return Vec::new();
    }
    if max_len == 0 || measure_text(markdown, unit) <= max_len {
        return vec![markdown.to_owned()];
    }

    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();
    for block in parse_blocks(markdown) {
        let text = render_block(&block);
        if measure_text(&text, unit) <= max_len {
            let candidate = if current.is_empty() {
                text.clone()
            } else {
                format!("{current}\n\n{text}")
            };
            if measure_text(&candidate, unit) <= max_len {
                current = candidate;
            } else {
                chunks.push(std::mem::take(&mut current));
                current = text;
            }
            continue;
        }
        if !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
        }
        chunks.extend(split_block(&block, unit, max_len));
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    if chunks.is_empty() {
        split_line(markdown, unit, max_len)
    } else {
        chunks
    }
}

fn parse_blocks(markdown: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut paragraph: Vec<String> = Vec::new();
    let mut fence: Option<String> = None;
    let mut fenced: Vec<String> = Vec::new();
    for line in markdown.lines() {
        if let Some(open) = fence.as_deref() {
            if is_closing_fence(line, open) {
                blocks.push(Block {
                    lines: std::mem::take(&mut fenced),
                    fence: fence.take(),
                });
            } else {
                fenced.push(line.to_owned());
            }
            continue;
        }
        if let Some(open) = fence_marker(line) {
            if !paragraph.is_empty() {
                blocks.push(Block {
                    lines: std::mem::take(&mut paragraph),
                    fence: None,
                });
            }
            fence = Some(open);
            continue;
        }
        if line.trim().is_empty() {
            if !paragraph.is_empty() {
                blocks.push(Block {
                    lines: std::mem::take(&mut paragraph),
                    fence: None,
                });
            }
            continue;
        }
        paragraph.push(line.to_owned());
    }
    if let Some(open) = fence {
        blocks.push(Block {
            lines: fenced,
            fence: Some(open),
        });
    } else if !paragraph.is_empty() {
        blocks.push(Block {
            lines: paragraph,
            fence: None,
        });
    }
    blocks
}

/// Return a backtick code fence strictly longer than any run of consecutive
/// backticks in `content`, with a minimum length of 3.
pub fn backtick_fence(content: &str) -> String {
    "`".repeat(max_consecutive_char(content, '`').max(2) + 1)
}

/// Return the longest contiguous run of `needle` in `text`.
fn max_consecutive_char(text: &str, needle: char) -> usize {
    let mut longest = 0usize;
    let mut current = 0usize;
    for ch in text.chars() {
        if ch == needle {
            current += 1;
            longest = longest.max(current);
        } else {
            current = 0;
        }
    }
    longest
}

fn render_block(block: &Block) -> String {
    match block.fence.as_deref() {
        // An unterminated block is closed here so every chunk stands alone.
        Some(open) => {
            let (open_line, close) = block_fences(open, &block.lines);
            let mut text = open_line;
            for line in &block.lines {
                text.push('\n');
                text.push_str(line);
            }
            text.push('\n');
            text.push_str(&close);
            text
        }
        None => block.lines.join("\n"),
    }
}

/// Split one oversized block into chunks, repeating fence markers on each.
fn split_block(block: &Block, unit: LengthUnit, max_len: usize) -> Vec<String> {
    let (open, close) = match block.fence.as_deref() {
        Some(open) => {
            let (open_line, close_line) = block_fences(open, &block.lines);
            (Some(open_line), Some(close_line))
        }
        None => (None, None),
    };
    let overhead = open.as_ref().map_or(0, |line| measure_text(line, unit) + 1)
        + close
            .as_ref()
            .map_or(0, |line| measure_text(line, unit) + 1);
    let budget = max_len.saturating_sub(overhead);
    if let Some(original) = &block.fence
        && (budget == 0
            || block
                .lines
                .iter()
                .flat_map(|line| line.chars())
                .any(|ch| measure_char(ch, unit) > budget))
    {
        let (marker, count, _) = parse_fence_open(original).expect("parsed opening fence");
        let close = std::iter::repeat_n(marker, count).collect::<String>();
        let literal = std::iter::once(original.as_str())
            .chain(block.lines.iter().map(String::as_str))
            .chain(std::iter::once(close.as_str()))
            .collect::<Vec<_>>()
            .join("\n");
        return split_line(&literal, unit, max_len);
    }

    let mut chunks: Vec<String> = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    let mut used = 0;
    for line in &block.lines {
        for piece in split_line(line, unit, budget) {
            let width = measure_text(&piece, unit);
            if !lines.is_empty() && used + 1 + width > budget {
                chunks.push(lines.join("\n"));
                lines.clear();
                used = 0;
            }
            used += usize::from(!lines.is_empty()) + width;
            lines.push(piece);
        }
    }
    if !lines.is_empty() {
        chunks.push(lines.join("\n"));
    }
    chunks
        .into_iter()
        .map(|body| match (&open, &close) {
            (Some(open), Some(close)) => format!("{open}\n{body}\n{close}"),
            _ => body,
        })
        .collect()
}

/// Split one line at character boundaries so no piece exceeds `budget` units.
fn split_line(line: &str, unit: LengthUnit, budget: usize) -> Vec<String> {
    if measure_text(line, unit) <= budget {
        return vec![line.to_owned()];
    }
    let mut pieces = Vec::new();
    let mut current = String::new();
    let mut width = 0;
    for character in line.chars() {
        let (character, character_width) = match measure_char(character, unit) {
            width if width > budget => ('?', 1),
            width => (character, width),
        };
        if width + character_width > budget && !current.is_empty() {
            pieces.push(std::mem::take(&mut current));
            width = 0;
        }
        current.push(character);
        width += character_width;
    }
    if !current.is_empty() {
        pieces.push(current);
    }
    pieces
}

fn measure_char(character: char, unit: LengthUnit) -> usize {
    match unit {
        LengthUnit::Chars => 1,
        LengthUnit::Utf16 => character.len_utf16(),
        LengthUnit::Bytes => character.len_utf8(),
    }
}

/// Parse an opening fence into `(marker, fence_len, info_string)`.
fn parse_fence_open(line: &str) -> Option<(char, usize, &str)> {
    let trimmed = line.trim_start();
    let marker = trimmed.chars().next()?;
    if !matches!(marker, '`' | '~') {
        return None;
    }
    let len = trimmed.chars().take_while(|ch| *ch == marker).count();
    if len < 3 {
        return None;
    }
    let info = &trimmed[len..];
    // Per CommonMark, a backtick code fence info string cannot contain backticks.
    if marker == '`' && info.contains('`') {
        return None;
    }
    Some((marker, len, info))
}

fn fence_marker(line: &str) -> Option<String> {
    parse_fence_open(line).map(|_| line.trim_start().to_owned())
}

fn is_closing_fence(line: &str, open: &str) -> bool {
    let Some((marker, open_len, _)) = parse_fence_open(open) else {
        return false;
    };
    let trimmed = line.trim();
    let count = trimmed.chars().count();
    count >= open_len && trimmed.chars().all(|character| character == marker)
}

/// Compute matching opening and closing fence lines that are at least as long
/// as the original fence and strictly longer than any run of fence characters
/// inside `lines` (minimum 3).
fn block_fences(open: &str, lines: &[String]) -> (String, String) {
    let (marker, open_len, info) = parse_fence_open(open).unwrap_or(('`', 3, ""));
    let max_inner = lines
        .iter()
        .map(|line| max_consecutive_char(line, marker))
        .max()
        .unwrap_or(0);
    let fence_len = open_len.max(max_inner + 1).max(3);
    let close = std::iter::repeat_n(marker, fence_len).collect::<String>();
    let open_line = format!("{close}{info}");
    (open_line, close)
}

/// One tool invocation shown under the assistant text.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ToolStatus {
    id: String,
    name: String,
    state: ToolState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToolState {
    Running,
    Done,
    Failed,
}

impl ToolState {
    fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }
}

/// Reduces the runtime events of one prompt run into a chat message body.
#[derive(Clone, Debug)]
pub struct Renderer {
    unit: LengthUnit,
    max_len: usize,
    text: String,
    thinking: String,
    tools: Vec<ToolStatus>,
    notice: Option<String>,
    finished: bool,
    silent: bool,
}

impl Renderer {
    /// Create a renderer for the limits of the chat's capabilities.
    pub fn new(capabilities: &Capabilities) -> Self {
        Self {
            unit: capabilities.text.length_unit,
            max_len: capabilities.text.max_len,
            text: String::new(),
            thinking: String::new(),
            tools: Vec::new(),
            notice: None,
            finished: false,
            silent: false,
        }
    }

    /// Whether the run's terminal event has been rendered.
    pub fn finished(&self) -> bool {
        self.finished
    }

    /// Whether the run settled silently (for example multi-user chitchat or
    /// `[[NO_REPLY]]`) and should produce no outbound IM message when empty.
    pub fn is_silent(&self) -> bool {
        self.silent
    }

    /// Apply one runtime event record.
    pub fn apply(&mut self, event: &Value) {
        match event.get("type").and_then(Value::as_str) {
            Some("message_start") if message_role(event.get("message")) == Some("assistant") => {
                self.text.clear();
                self.thinking.clear();
                self.tools.clear();
                self.notice = None;
            }
            Some("message_update") => {
                let Some(inner) = event.get("assistantMessageEvent") else {
                    return;
                };
                match inner.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        if let Some(delta) = inner.get("delta").and_then(Value::as_str) {
                            if !self.thinking.is_empty() {
                                self.thinking.clear();
                            }
                            self.text.push_str(delta);
                            self.notice = None;
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(delta) = inner.get("delta").and_then(Value::as_str) {
                            self.thinking.push_str(delta);
                        }
                    }
                    // Text, thinking, and tool-call boundaries change no chat content.
                    Some(
                        "text_start" | "text_end" | "thinking_start" | "thinking_end"
                        | "toolcall_start" | "toolcall_delta" | "toolcall_end",
                    ) => {}
                    _ => {}
                }
            }
            Some("message_end") if message_role(event.get("message")) == Some("assistant") => {
                if let Some(text) = assistant_text(event.get("message"))
                    && !text.trim().is_empty()
                {
                    self.text = text;
                }
                self.thinking.clear();
            }
            Some("tool_execution_start") => {
                let id = string_field(event, "toolCallId").unwrap_or_default();
                let name = string_field(event, "toolName").unwrap_or_else(|| "tool".to_owned());
                self.tools.retain(|tool| tool.id != id);
                self.tools.push(ToolStatus {
                    id,
                    name,
                    state: ToolState::Running,
                });
                while self.tools.len() > MAX_TOOL_LINES {
                    self.tools.remove(0);
                }
            }
            Some("tool_execution_update") => {}
            Some("tool_execution_end") => {
                let id = string_field(event, "toolCallId").unwrap_or_default();
                let failed = event
                    .get("isError")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                match self.tools.iter_mut().find(|tool| tool.id == id) {
                    Some(tool) => {
                        tool.state = if failed {
                            ToolState::Failed
                        } else {
                            ToolState::Done
                        };
                    }
                    None => {
                        let name =
                            string_field(event, "toolName").unwrap_or_else(|| "tool".to_owned());
                        self.tools.push(ToolStatus {
                            id,
                            name,
                            state: if failed {
                                ToolState::Failed
                            } else {
                                ToolState::Done
                            },
                        });
                        while self.tools.len() > MAX_TOOL_LINES {
                            self.tools.remove(0);
                        }
                    }
                }
            }
            Some("auto_retry_start") => {
                let attempt = event
                    .get("attempt")
                    .and_then(Value::as_u64)
                    .unwrap_or_default();
                let max = event
                    .get("maxAttempts")
                    .and_then(Value::as_u64)
                    .unwrap_or_default();
                self.notice = Some(format!("retrying (attempt {attempt}/{max})…"));
            }
            Some("auto_retry_end") => {
                let success = event
                    .get("success")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.notice = (!success).then(|| "retry failed".to_owned());
            }
            Some("compaction_start") => self.notice = Some("compacting context…".to_owned()),
            Some("compaction_end") => {
                let aborted = event
                    .get("aborted")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let outcome = event
                    .get("outcome")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                self.notice = Some(match outcome {
                    "failed" => "compaction failed".to_owned(),
                    _ if aborted => "compaction aborted".to_owned(),
                    _ => "context compacted".to_owned(),
                });
            }
            Some("session_settled") => {
                self.finished = true;
                self.silent = event
                    .get("silent")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let outcome = event
                    .get("outcome")
                    .and_then(Value::as_str)
                    .unwrap_or("completed");
                if outcome != "completed" {
                    let error = event.get("error").and_then(Value::as_str);
                    self.notice = Some(match error {
                        Some(error) => format!("run {outcome}: {error}"),
                        None => format!("run {outcome}"),
                    });
                }
            }
            _ => {}
        }
    }

    /// The assembled message body without chunking.
    pub fn body(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        let text = self.text.trim_end();
        if !text.is_empty() {
            parts.push(text.to_owned());
        } else if !self.thinking.is_empty() {
            parts.push("_thinking…_".to_owned());
        }
        if !self.tools.is_empty() {
            let mut lines = String::new();
            for tool in &self.tools {
                if !lines.is_empty() {
                    lines.push('\n');
                }
                lines.push_str(&format!("- {} · {}", tool.name, tool.state.label()));
            }
            parts.push(lines);
        }
        if let Some(notice) = &self.notice {
            parts.push(format!("_{notice}_"));
        }
        parts.join("\n\n")
    }

    /// The message documents for the current state.
    pub fn documents(&self) -> Vec<Document> {
        self.documents_for(&self.body())
    }

    /// Apply this run's original text limits to native or plugin-rendered markdown.
    pub(crate) fn documents_for(&self, markdown: &str) -> Vec<Document> {
        text_documents(markdown, self.unit, self.max_len)
    }
}

fn message_role(message: Option<&Value>) -> Option<&str> {
    message?.get("role")?.as_str()
}

fn string_field(event: &Value, key: &str) -> Option<String> {
    event.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// The text blocks of one Pi assistant message.
fn assistant_text(message: Option<&Value>) -> Option<String> {
    let message = message?;
    match message.get("content") {
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Array(blocks)) => {
            let mut text = String::new();
            for block in blocks {
                if block.get("type").and_then(Value::as_str) != Some("text") {
                    continue;
                }
                let Some(part) = block.get("text").and_then(Value::as_str) else {
                    continue;
                };
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(part);
            }
            Some(text)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn choice_button(text: impl Into<String>, value: impl Into<String>) -> Button {
        Button {
            text: text.into(),
            value: value.into(),
            style: crate::im::channel::ButtonStyle::Default,
        }
    }

    fn caps(max_len: usize, unit: LengthUnit) -> Capabilities {
        let mut capabilities = Capabilities::minimal(max_len);
        capabilities.text.length_unit = unit;
        capabilities
    }

    #[test]
    fn text_deltas_and_tool_executions_build_one_body() {
        let mut renderer = Renderer::new(&caps(4096, LengthUnit::Chars));
        renderer.apply(&json!({"type": "message_start", "message": {"role": "assistant"}}));
        renderer.apply(&json!({
            "type": "message_update",
            "assistantMessageEvent": {"type": "text_delta", "contentIndex": 0, "delta": "Hello"},
        }));
        renderer.apply(&json!({
            "type": "tool_execution_start",
            "toolCallId": "call-1",
            "toolName": "read",
            "args": {},
        }));
        renderer.apply(&json!({
            "type": "message_update",
            "assistantMessageEvent": {"type": "text_delta", "contentIndex": 0, "delta": " world"},
        }));
        renderer.apply(&json!({
            "type": "tool_execution_end",
            "toolCallId": "call-1",
            "toolName": "read",
            "isError": false,
            "result": {"content": []},
        }));
        assert_eq!(renderer.body(), "Hello world\n\n- read · done");
    }

    #[test]
    fn the_final_message_text_replaces_streamed_text() {
        let mut renderer = Renderer::new(&caps(4096, LengthUnit::Chars));
        renderer.apply(&json!({
            "type": "message_update",
            "assistantMessageEvent": {"type": "text_delta", "delta": "part"},
        }));
        renderer.apply(&json!({
            "type": "message_end",
            "message": {"role": "assistant", "content": [{"type": "text", "text": "complete answer"}]},
        }));
        assert_eq!(renderer.body(), "complete answer");
    }

    #[test]
    fn at_most_three_tool_lines_are_kept() {
        let mut renderer = Renderer::new(&caps(4096, LengthUnit::Chars));
        for index in 0..5 {
            renderer.apply(&json!({
                "type": "tool_execution_start",
                "toolCallId": format!("call-{index}"),
                "toolName": format!("tool{index}"),
            }));
        }
        let body = renderer.body();
        assert_eq!(body.lines().count(), MAX_TOOL_LINES);
        assert!(body.contains("tool4"));
        assert!(!body.contains("tool1"));
    }

    #[test]
    fn a_settled_run_keeps_a_short_notice() {
        let mut renderer = Renderer::new(&caps(4096, LengthUnit::Chars));
        renderer.apply(&json!({
            "type": "auto_retry_start",
            "attempt": 1,
            "maxAttempts": 3,
            "delayMs": 2000,
            "errorMessage": "overloaded",
        }));
        assert_eq!(renderer.body(), "_retrying (attempt 1/3)…_");
        renderer.apply(&json!({"type": "auto_retry_end", "success": true, "attempt": 1}));
        assert_eq!(renderer.body(), "");
        renderer.apply(&json!({
            "type": "session_settled",
            "promptId": "p",
            "outcome": "failed",
            "success": false,
            "error": "boom",
        }));
        assert!(renderer.finished());
        assert_eq!(renderer.body(), "_run failed: boom_");
    }

    #[test]
    fn thinking_is_visible_only_before_the_answer_starts() {
        let mut renderer = Renderer::new(&caps(4096, LengthUnit::Chars));
        renderer.apply(&json!({
            "type": "message_update",
            "assistantMessageEvent": {"type": "thinking_delta", "delta": "hmm"},
        }));
        assert_eq!(renderer.body(), "_thinking…_");
        renderer.apply(&json!({
            "type": "message_update",
            "assistantMessageEvent": {"type": "text_delta", "delta": "answer"},
        }));
        assert_eq!(renderer.body(), "answer");
    }

    #[test]
    fn chunking_never_splits_a_utf16_surrogate_pair() {
        let text = "😀".repeat(10);
        let chunks = chunk_markdown(&text, LengthUnit::Utf16, 8);
        assert_eq!(chunks.len(), 3);
        let widths: Vec<usize> = chunks
            .iter()
            .map(|chunk| measure_text(chunk, LengthUnit::Utf16))
            .collect();
        assert_eq!(widths, vec![8, 8, 4]);
        for chunk in &chunks {
            assert!(chunk.chars().all(|character| character == '😀'));
        }
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn chunking_never_splits_a_utf8_scalar() {
        let text = "a😀b".repeat(4);
        let chunks = chunk_markdown(&text, LengthUnit::Bytes, 5);
        for chunk in &chunks {
            assert!(measure_text(chunk, LengthUnit::Bytes) <= 5);
        }
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn chunking_prefers_paragraph_boundaries() {
        let markdown = "first paragraph\n\nsecond paragraph\n\nthird paragraph";
        let chunks = chunk_markdown(markdown, LengthUnit::Chars, 20);
        assert_eq!(
            chunks,
            vec![
                "first paragraph".to_owned(),
                "second paragraph".to_owned(),
                "third paragraph".to_owned()
            ]
        );
    }

    #[test]
    fn every_chunk_of_a_long_code_block_keeps_its_fence() {
        let markdown = "```rust\nlet a = 1;\nlet b = 2;\nlet c = 3;\n```";
        let chunks = chunk_markdown(markdown, LengthUnit::Chars, 24);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            assert!(chunk.starts_with("```rust"), "{chunk}");
            assert!(chunk.ends_with("```"), "{chunk}");
            assert!(measure_text(chunk, LengthUnit::Chars) <= 24, "{chunk}");
        }
    }

    #[test]
    fn fences_whitespace_and_unicode_fit_tight_platform_limits() {
        let markdown = "```rust\n😀😀😀\n```";
        for limit in [8, 13, 14] {
            let chunks = chunk_markdown(markdown, LengthUnit::Bytes, limit);
            assert!(chunks.iter().all(|chunk| chunk.len() <= limit));
            assert_eq!(chunks.concat(), markdown);
        }
        let whitespace = " \n".repeat(20);
        let chunks = chunk_markdown(&whitespace, LengthUnit::Bytes, 4);
        assert!(chunks.iter().all(|chunk| chunk.len() <= 4));
        assert_eq!(chunks.concat(), whitespace);
        assert_eq!(
            chunk_markdown("x😀y", LengthUnit::Utf16, 1),
            ["x", "?", "y"]
        );
        assert_eq!(
            Renderer::new(&caps(1, LengthUnit::Bytes)).documents()[0].markdown,
            "?"
        );
    }

    #[test]
    fn an_unclosed_fence_is_closed_in_every_chunk() {
        let markdown = "```\nline one\nline two\nline three\nline four";
        let chunks = chunk_markdown(markdown, LengthUnit::Chars, 20);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            assert!(chunk.starts_with("```\n"), "{chunk}");
            assert!(chunk.ends_with("\n```"), "{chunk}");
        }
    }

    #[test]
    fn dynamic_backtick_fences_preserve_nested_triple_and_quadruple_backticks() {
        assert_eq!(backtick_fence("plain"), "```");
        assert_eq!(backtick_fence("`one` ``two``"), "```");
        assert_eq!(backtick_fence("```rust\ncode\n```"), "````");
        assert_eq!(backtick_fence("````md\n```rust\n```\n````"), "`````");

        // A 4-backtick block containing inner ``` lines must not close early
        // and must repeat 4-backtick fences on every split chunk.
        let markdown = "````md\n```rust\nlet a = 1;\n```\n```rust\nlet b = 2;\n```\n````";
        let chunks = chunk_markdown(markdown, LengthUnit::Chars, 34);
        assert!(chunks.len() > 1, "{chunks:?}");
        for chunk in &chunks {
            assert!(chunk.starts_with("````md\n"), "{chunk}");
            assert!(chunk.ends_with("\n````"), "{chunk}");
            assert!(measure_text(chunk, LengthUnit::Chars) <= 34, "{chunk}");
        }

        // A 5-backtick block containing inner ```` lines preserves 5-backtick fences.
        let nested5 = "`````json\n{\"doc\": \"````code````\"}\nline two\nline three\n`````";
        let chunks = chunk_markdown(nested5, LengthUnit::Chars, 48);
        assert!(chunks.len() > 1, "{chunks:?}");
        for chunk in &chunks {
            assert!(chunk.starts_with("`````json\n"), "{chunk}");
            assert!(chunk.ends_with("\n`````"), "{chunk}");
            assert!(measure_text(chunk, LengthUnit::Chars) <= 48, "{chunk}");
        }
    }

    #[test]
    fn a_document_without_content_renders_a_placeholder() {
        let documents = chunk_document("", &caps(100, LengthUnit::Chars), Vec::new());
        assert_eq!(documents.len(), 1);
        assert_eq!(documents[0].markdown, PLACEHOLDER);
    }

    #[test]
    fn buttons_are_attached_to_the_last_chunk_only() {
        let markdown = "first paragraph\n\nsecond paragraph";
        let mut capabilities = caps(18, LengthUnit::Chars);
        capabilities.buttons = crate::im::channel::ButtonsCapability {
            supported: true,
            max_rows: 2,
            max_per_row: 2,
            callback_data_max_bytes: 64,
        };
        let documents = chunk_document(
            markdown,
            &capabilities,
            vec![vec![choice_button("Yes", "t1")]],
        );
        assert_eq!(documents.len(), 2);
        assert!(documents[0].buttons.is_empty());
        assert_eq!(documents[1].buttons[0][0].value, "t1");
    }

    #[test]
    fn the_edit_interval_has_a_platform_floor() {
        let mut capabilities = caps(100, LengthUnit::Chars);
        assert_eq!(edit_interval(&capabilities), Duration::from_millis(800));
        capabilities.edit.min_interval_ms = 1200;
        assert_eq!(edit_interval(&capabilities), Duration::from_millis(1200));
    }

    #[test]
    fn silent_session_settled_marks_renderer_silent_without_content() {
        let mut renderer = Renderer::new(&caps(4096, LengthUnit::Chars));
        renderer.apply(&serde_json::json!({
            "type": "session_settled",
            "outcome": "completed",
            "silent": true,
        }));
        assert!(renderer.finished());
        assert!(renderer.is_silent());
        assert!(renderer.body().trim().is_empty());
    }
}
