//! Appending to the transcript: text, markers, tool calls, images and history.

use super::*;

impl Transcript {
    pub(crate) fn push_str(&mut self, value: &str) {
        let escaped = Self::escape_reserved_markers(value);
        self.text.push_str(&escaped);
        self.note_text_change();
    }

    pub(crate) fn push_escaped_str(&mut self, value: &str) {
        self.text.push_str(value);
        self.note_text_change();
    }

    pub(crate) fn note_text_change(&mut self) {
        self.text_revision = self.text_revision.wrapping_add(1);
    }

    /// Cuts the text back to `len` bytes, the way a retried or corrected stream drops what it had
    /// streamed. The layout only re-parses the text past the blocks it keeps, so the cut is recorded
    /// for it to drop the blocks that held the removed text.
    pub(crate) fn truncate_text(&mut self, len: usize) {
        if len >= self.text.len() {
            return;
        }
        self.text.truncate(len);
        self.note_text_rewrite(len);
    }

    /// Replaces an already escaped piece and reopens the affected render blocks.
    pub(crate) fn replace_escaped_text(&mut self, range: std::ops::Range<usize>, value: &str) {
        let start = range.start;
        self.text.replace_range(range, value);
        self.note_text_rewrite(start);
    }

    fn note_text_rewrite(&mut self, len: usize) {
        self.note_text_change();
        let cut = self
            .truncated_to
            .get()
            .map_or(len, |earlier| earlier.min(len));
        self.truncated_to.set(Some(cut));
    }

    fn note_detail_change(&mut self, detail_id: u64) {
        let revision = self.detail_revisions.entry(detail_id).or_insert(0);
        *revision = revision.wrapping_add(1);
    }

    /// Escapes every reserved marker so it paints as text, in one pass instead of one rewrite per
    /// marker prefix: streaming text pays this on every delta.
    pub(crate) fn escape_reserved_markers(value: &str) -> String {
        const ESCAPED_PREFIX: &str = "\u{e000}vanora-text:";
        const PREFIXES: [&str; 6] = [
            TOOL_DETAIL_MARKER_PREFIX,
            BASH_BLOCK_MARKER_PREFIX,
            TRANSCRIPT_IMAGE_MARKER_PREFIX,
            MARKDOWN_MARKER_PREFIX,
            TRANSCRIPT_THEME_STYLE_MARKER_PREFIX,
            SUMMARY_CARD_START_MARKER_PREFIX,
        ];
        if !value.contains(TRANSCRIPT_MARKER_LEAD) {
            return value.to_owned();
        }
        let mut escaped = String::with_capacity(value.len());
        let mut rest = value;
        while let Some(index) = rest.find(TRANSCRIPT_MARKER_LEAD) {
            let (before, from_lead) = rest.split_at(index);
            escaped.push_str(before);
            match PREFIXES
                .iter()
                .find(|prefix| from_lead.starts_with(**prefix))
            {
                Some(prefix) => {
                    escaped.push_str(ESCAPED_PREFIX);
                    rest = &from_lead[prefix.len()..];
                }
                None => {
                    escaped.push(TRANSCRIPT_MARKER_LEAD);
                    rest = &from_lead[TRANSCRIPT_MARKER_LEAD.len_utf8()..];
                }
            }
        }
        escaped.push_str(rest);
        escaped
    }

    pub(crate) fn push(&mut self, value: char) {
        self.text.push(value);
        self.note_text_change();
    }

    pub(crate) fn begin_markdown(&mut self) {
        self.text.push_str(MARKDOWN_START_MARKER);
        self.note_text_change();
    }

    pub(crate) fn end_markdown(&mut self) {
        self.text.push_str(MARKDOWN_END_MARKER);
        self.note_text_change();
    }

    /// Adds the plain row that separates adjacent message or tool components.
    ///
    /// A tool card ends on a blank row of its own, which already separates it from what follows,
    /// so after a card this only ends the card's row.
    pub(crate) fn separate_message(&mut self) {
        if ends_with_tool_card(&self.text) {
            if !self.text.ends_with('\n') {
                self.push('\n');
            }
            return;
        }
        if self
            .text
            .strip_suffix(MARKDOWN_END_MARKER)
            .is_some_and(|markdown| !markdown.ends_with('\n'))
        {
            self.text.push('\n');
        }
        self.push('\n');
    }

    pub(crate) fn begin_theme_style(&mut self, foreground: &str, background: Option<&str>) {
        self.text.push_str(&format!(
            "{TRANSCRIPT_THEME_STYLE_MARKER_PREFIX}start:{foreground}:{}\u{e001}",
            background.unwrap_or_default()
        ));
        self.note_text_change();
    }

    pub(crate) fn end_theme_style(&mut self) {
        self.text.push_str(TRANSCRIPT_THEME_STYLE_END_MARKER);
        self.note_text_change();
    }

    /// Pushes `text` in the theme colour of `foreground`.
    pub(crate) fn push_theme_style(
        &mut self,
        foreground: &str,
        background: Option<&str>,
        text: &str,
    ) {
        self.begin_theme_style(foreground, background);
        self.push_str(text);
        self.end_theme_style();
    }

    pub(crate) fn begin_thinking(&mut self) {
        self.text.push_str(THINKING_START_MARKER);
        self.begin_markdown();
    }

    pub(crate) fn end_thinking(&mut self) {
        self.text.push_str(MARKDOWN_END_MARKER);
        self.text.push_str(THINKING_END_MARKER);
        self.note_text_change();
    }

    /// Places one finished `!` command in the transcript as a bordered block. The marker keeps its
    /// position when later text arrives, so the box stays where the command ran instead of moving
    /// to the tail of the document.
    pub(crate) fn record_bash_block(&mut self, block: BashBlock) {
        self.next_bash_id = self.next_bash_id.saturating_add(1).max(1);
        let id = self.next_bash_id;
        self.bash_blocks.insert(id, block);
        self.text.push('\n');
        self.text.push_str(&format!(
            "{BASH_BLOCK_MARKER_PREFIX}{id}{TOOL_DETAIL_MARKER_SUFFIX}"
        ));
        self.text.push('\n');
        self.note_text_change();
    }

    pub(crate) fn record_tool_start(&mut self, call_id: String, name: String, input: Value) {
        let detail_id = self
            .call_detail_ids
            .get(&call_id)
            .copied()
            .unwrap_or_else(|| {
                self.next_detail_id = self.next_detail_id.saturating_add(1).max(1);
                let detail_id = self.next_detail_id;
                self.tool_details.insert(
                    detail_id,
                    ToolCallDetails {
                        name: name.clone(),
                        input: input.clone(),
                        output: None,
                        output_newlines: 0,
                        preview_details: None,
                        result_details: None,
                        finished: false,
                        output_truncated: false,
                        image_previews: Vec::new(),
                        is_error: false,
                        duration_ms: None,
                    },
                );
                if !call_id.is_empty() {
                    self.call_detail_ids.insert(call_id.clone(), detail_id);
                }
                self.tool_order.push(detail_id);
                // A card always starts after one blank row, whether it follows text, a thinking
                // block or a user message: its top border never touches the row above it. A card
                // ends on a blank row of its own, so one that follows another card needs no more.
                let wanted = if self.text.is_empty() {
                    0
                } else if ends_with_tool_card(&self.text) {
                    1
                } else {
                    2
                };
                for _ in trailing_newlines(&self.text)..wanted {
                    self.text.push('\n');
                }
                self.text.push_str(&tool_detail_marker(detail_id));
                self.text.push('\n');
                self.note_text_change();
                detail_id
            });

        if let Some(detail) = self.tool_details.get_mut(&detail_id) {
            detail.name = name;
            detail.input = input;
        }
        self.note_detail_change(detail_id);
    }

    pub(crate) fn record_tool_preview(&mut self, call_id: &str, details: Value) -> bool {
        let Some(detail_id) = self.call_detail_ids.get(call_id).copied() else {
            return false;
        };
        let Some(detail) = self.tool_details.get_mut(&detail_id) else {
            return false;
        };
        if detail.name != "edit" || detail.finished {
            return false;
        }
        detail.preview_details = Some(details);
        self.note_detail_change(detail_id);
        true
    }

    pub(crate) fn record_tool_end(
        &mut self,
        call_id: &str,
        output: String,
        is_error: bool,
        duration_ms: Option<u64>,
        result_details: Option<Value>,
    ) -> bool {
        let Some(detail_id) = self.call_detail_ids.get(call_id).copied() else {
            return false;
        };
        let Some(detail) = self.tool_details.get_mut(&detail_id) else {
            return false;
        };
        detail.output_newlines = output.bytes().filter(|byte| *byte == b'\n').count();
        detail.output = Some(output);
        if detail.name == "edit" {
            if is_error {
                // A failed write never applied the previewed diff.
                detail.preview_details = None;
            } else if result_details
                .as_ref()
                .is_some_and(|details| details.get("diff").and_then(Value::as_str).is_some())
            {
                detail.preview_details = result_details;
            }
            detail.result_details = None;
        } else {
            detail.preview_details = None;
            detail.result_details = result_details;
        }
        detail.finished = true;
        detail.output_truncated = false;
        detail.is_error = is_error;
        detail.duration_ms = duration_ms;
        self.note_detail_change(detail_id);
        true
    }

    pub(crate) fn record_tool_output(
        &mut self,
        call_id: &str,
        delta: &str,
        truncated: bool,
    ) -> bool {
        if delta.is_empty() && !truncated {
            return false;
        }
        let Some(detail_id) = self.call_detail_ids.get(call_id).copied() else {
            return false;
        };
        let Some(detail) = self.tool_details.get_mut(&detail_id) else {
            return false;
        };
        if truncated {
            detail.output = Some(String::new());
            detail.output_newlines = 0;
            detail.output_truncated = true;
        }
        let output = detail.output.get_or_insert_with(String::new);
        output.push_str(delta);
        detail.output_newlines = detail
            .output_newlines
            .saturating_add(delta.bytes().filter(|byte| *byte == b'\n').count());
        detail.output_truncated |= trim_tool_output_tail(output, &mut detail.output_newlines);
        self.note_detail_change(detail_id);
        true
    }

    pub(crate) fn record_tool_result_images(&mut self, call_id: &str, content: &[Value]) {
        if !self.image_previews_enabled {
            return;
        }
        let available_previews =
            MAX_TRANSCRIPT_IMAGE_PREVIEWS.saturating_sub(self.image_preview_count);
        if available_previews == 0 {
            return;
        }
        let Some(detail_id) = self.call_detail_ids.get(call_id).copied() else {
            return;
        };
        let Some(detail) = self.tool_details.get_mut(&detail_id) else {
            return;
        };
        if !detail.image_previews.is_empty() {
            return;
        }
        let mut images = content
            .iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("image"));
        let Some(first_image) = images.next() else {
            return;
        };
        let image_width_cells = self.image_width_cells;
        detail.image_previews.clear();
        detail.image_previews.push(render_image_preview_with_width(
            first_image,
            image_width_cells,
        ));
        let mut rendered_previews = 1usize;
        let per_result_limit = MAX_TOOL_IMAGE_PREVIEWS.min(available_previews);
        for image in images.by_ref().take(per_result_limit.saturating_sub(1)) {
            detail
                .image_previews
                .push(render_image_preview_with_width(image, image_width_cells));
            rendered_previews = rendered_previews.saturating_add(1);
        }
        if images.next().is_some() {
            detail.image_previews.push(widgets::text::raw_rows(&format!(
                "[Additional image previews omitted (limit: {MAX_TOOL_IMAGE_PREVIEWS} per tool result, {MAX_TRANSCRIPT_IMAGE_PREVIEWS} per transcript).]"
            )));
        }
        self.image_preview_count = self.image_preview_count.saturating_add(rendered_previews);
        self.note_detail_change(detail_id);
    }

    pub(crate) fn record_tool_result_message_images(&mut self, message: &Value) {
        if message.get("role").and_then(Value::as_str) != Some("toolResult") {
            return;
        }
        let Some(call_id) = message.get("toolCallId").and_then(Value::as_str) else {
            return;
        };
        let Some(content) = message.get("content").and_then(Value::as_array) else {
            return;
        };
        self.record_tool_result_images(call_id, content);
    }

    pub(crate) fn record_message_images(&mut self, message: &Value) {
        let role = message.get("role").and_then(Value::as_str);
        if !matches!(role, Some("user" | "assistant")) {
            return;
        }
        let content = message
            .get("content")
            .and_then(Value::as_array)
            .or_else(|| {
                message
                    .get("replay")
                    .and_then(|replay| replay.get("content"))
                    .and_then(Value::as_array)
            });
        let Some(content) = content else {
            return;
        };
        self.record_inline_image_blocks(
            content
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("image")),
        );
    }

    pub(crate) fn record_persisted_user_images(&mut self, payload: &Value) {
        let Some(images) = payload.get("images").and_then(Value::as_array) else {
            return;
        };
        self.record_inline_image_blocks(images.iter());
    }

    pub(crate) fn record_inline_image_blocks<'a>(
        &mut self,
        images: impl Iterator<Item = &'a Value>,
    ) {
        if !self.image_previews_enabled {
            return;
        }
        let mut images = images.peekable();
        if images.peek().is_none() {
            return;
        }
        let allowed = MAX_MESSAGE_IMAGE_PREVIEWS
            .min(MAX_TRANSCRIPT_IMAGE_PREVIEWS.saturating_sub(self.image_preview_count));
        if allowed == 0 {
            return;
        }
        if !self.text.is_empty() && !self.text.ends_with('\n') {
            self.push_escaped_str("\n");
        }
        let image_width_cells = self.image_width_cells;
        let mut preview_count = 0usize;
        for image in images.by_ref().take(allowed) {
            let index = self.inline_previews.len();
            self.inline_previews
                .push(render_image_preview_with_width(image, image_width_cells));
            self.push_escaped_str(&transcript_image_marker(index));
            self.push_escaped_str("\n");
            preview_count = preview_count.saturating_add(1);
        }
        if images.next().is_some() {
            self.push_escaped_str(&format!(
                "[Additional image previews omitted (limit: {MAX_MESSAGE_IMAGE_PREVIEWS} per message, {MAX_TRANSCRIPT_IMAGE_PREVIEWS} per transcript).]\n"
            ));
        }
        if preview_count == 0 {
            return;
        }
        self.push_escaped_str("\n");
        self.image_preview_count = self.image_preview_count.saturating_add(preview_count);
    }

    pub(crate) fn record_persisted_tool_result_images(&mut self, payload: &Value) {
        let replay = payload.get("replay");
        let Some(replay) = replay else {
            return;
        };
        let call_id = replay
            .get("tool_call_id")
            .or_else(|| replay.get("toolCallId"))
            .or_else(|| payload.get("id"))
            .and_then(Value::as_str);
        let Some(call_id) = call_id else {
            return;
        };
        let Some(content) = replay.get("content").and_then(Value::as_array) else {
            return;
        };
        self.record_tool_result_images(call_id, content);
    }

    pub(crate) fn tool_detail_ids_in_order(&self) -> &[u64] {
        &self.tool_order
    }

    /// Rescans the transcript text for tool detail markers; only needed when history is spliced in
    /// front of, or replaced by, existing text.
    fn rebuild_tool_order(&mut self) {
        self.tool_order.clear();
        let mut rest = self.text.as_str();
        while let Some(marker_start) = rest.find(TOOL_DETAIL_MARKER_PREFIX) {
            let marker_body = &rest[marker_start + TOOL_DETAIL_MARKER_PREFIX.len()..];
            let Some(marker_end) = marker_body.find(TOOL_DETAIL_MARKER_SUFFIX) else {
                break;
            };
            if let Ok(detail_id) = marker_body[..marker_end].parse::<u64>()
                && self.tool_details.contains_key(&detail_id)
                && !self.tool_order.contains(&detail_id)
            {
                self.tool_order.push(detail_id);
            }
            rest = &marker_body[marker_end + TOOL_DETAIL_MARKER_SUFFIX.len_utf8()..];
        }
    }

    /// Replace the conversation, keeping the transcript rendering settings.
    pub(crate) fn replace_history_after_header(&mut self, mut history: Transcript) {
        let image_previews_enabled = self.image_previews_enabled;
        let image_width_cells = self.image_width_cells;
        if !image_previews_enabled {
            history.clear_image_previews();
        }
        *self = history;
        self.image_previews_enabled = image_previews_enabled;
        self.image_width_cells = image_width_cells;
        self.drop_render_cache();
        self.rebuild_tool_order();
    }

    pub(crate) fn merge_history_after_header(&mut self, history: Transcript) {
        self.merge_history_after_header_at(history, None);
    }

    pub(crate) fn history_insert_offset(&self) -> usize {
        self.text
            .find("\n\n")
            .map_or(self.text.len(), |index| index + 2)
    }

    /// [`Transcript::merge_history_after_header`], and where byte `anchor` of `history`'s text
    /// lands in this transcript's text once merged.
    ///
    /// The merge renumbers the markers in the history's text, which can change its length, so
    /// the anchor moves by the header in front of it and by the renumbering of the text before it.
    /// `anchor` sits between two entries, so no marker straddles it.
    pub(crate) fn merge_history_after_header_at(
        &mut self,
        mut history: Transcript,
        anchor: Option<usize>,
    ) -> Option<usize> {
        if !self.image_previews_enabled {
            history.clear_image_previews();
        }
        let insert_at = self.history_insert_offset();
        let history_image_preview_count = history.image_preview_count;
        let mut detail_ids = HashMap::new();
        for (old_id, detail) in history.tool_details {
            self.next_detail_id = self.next_detail_id.saturating_add(1).max(1);
            let new_id = self.next_detail_id;
            detail_ids.insert(old_id, new_id);
            self.tool_details.insert(new_id, detail);
        }
        for (call_id, old_id) in history.call_detail_ids {
            if let Some(new_id) = detail_ids.get(&old_id) {
                self.call_detail_ids.insert(call_id, *new_id);
            }
        }
        let preview_offset = self.inline_previews.len();
        let history_preview_count = history.inline_previews.len();
        self.inline_previews.extend(history.inline_previews);
        // One pass renames every marker from the old numbering: renaming them one id at a time
        // copied the whole text per marker, and renamed again a marker whose new id another old
        // marker still had to give up.
        let history_text = renumber_transcript_markers(
            &history.text,
            &detail_ids,
            preview_offset,
            history_preview_count,
        );
        let anchor = anchor
            .filter(|anchor| history.text.is_char_boundary(*anchor))
            .map(|anchor| {
                let before = renumber_transcript_markers(
                    &history.text[..anchor],
                    &detail_ids,
                    preview_offset,
                    history_preview_count,
                );
                insert_at + before.len()
            });
        self.image_preview_count = self
            .image_preview_count
            .saturating_add(history_image_preview_count)
            .min(MAX_TRANSCRIPT_IMAGE_PREVIEWS);
        self.text.insert_str(insert_at, &history_text);
        self.note_text_change();
        self.drop_render_cache();
        self.rebuild_tool_order();
        anchor
    }

    pub(crate) fn replace_history(&mut self, header: String, mut history: Transcript) {
        let image_previews_enabled = self.image_previews_enabled;
        let image_width_cells = self.image_width_cells;
        if !image_previews_enabled {
            history.clear_image_previews();
        }
        history.text.insert_str(0, &header);
        *self = history;
        self.image_previews_enabled = image_previews_enabled;
        self.image_width_cells = image_width_cells;
        self.note_text_change();
        self.drop_render_cache();
        self.rebuild_tool_order();
    }
}

/// Whether the last block `text` paints is a tool card, past the newlines that follow it.
fn ends_with_tool_card(text: &str) -> bool {
    let trimmed = text.trim_end_matches('\n');
    trimmed.ends_with(TOOL_DETAIL_MARKER_SUFFIX)
        && trimmed
            .rfind(TRANSCRIPT_MARKER_LEAD)
            .is_some_and(|start| trimmed[start..].starts_with(TOOL_DETAIL_MARKER_PREFIX))
}

/// The newlines `text` ends on, looking through the end markers that close a styled, markdown or
/// thinking run, since those paint no row of their own.
fn trailing_newlines(text: &str) -> usize {
    let mut rest = text;
    let mut count = 0;
    loop {
        if let Some(stripped) = rest.strip_suffix('\n') {
            count += 1;
            rest = stripped;
        } else if let Some(stripped) = [
            MARKDOWN_END_MARKER,
            TRANSCRIPT_THEME_STYLE_END_MARKER,
            THINKING_END_MARKER,
        ]
        .iter()
        .find_map(|marker| rest.strip_suffix(marker))
        {
            rest = stripped;
        } else {
            return count;
        }
    }
}

/// Paint a user message that brings answers back to a non-blocking `ask` as the reader's own
/// message: a heading, then one `question → answer` line per question, instead of the text
/// written for the model. Returns whether `text` was such a message.
///
/// The TUI paints the prompts it sends itself, but these answers reach the session from the
/// question panel, maybe in another client, so this is where the reader sees what they answered.
pub(crate) fn append_deferred_answers(transcript: &mut Transcript, text: &str) -> bool {
    let Some((_, lines)) = vanora_protocol::ask::parse_deferred_answer_message(text) else {
        return false;
    };
    append_user_transcript_message(
        transcript,
        &format!("*Answered the agent's questions*\n\n{lines}"),
        "",
    );
    true
}

pub(crate) fn append_user_transcript_message(
    transcript: &mut Transcript,
    text: &str,
    image_marker: &str,
) {
    if !transcript.is_empty() {
        transcript.separate_message();
    }
    transcript.begin_theme_style("userMessageText", Some("userMessageBg"));
    transcript.begin_markdown();
    // pi's Markdown paddingY=1: the blank rows above and below the text belong to the message, so
    // they carry `userMessageBg` like the text does. The trailing blank row the block ends on sits
    // past the band, which is what separates the message from the output that follows it.
    let mut content = String::from("\n");
    content.push_str(text);
    content.push_str(image_marker);
    // The message ends on a blank band row of its own; the row past the band separates it from
    // the output below, the way pi's Markdown padding sits inside the message.
    content.push_str("\n\n");
    transcript.push_str(&content);
    transcript.end_markdown();
    transcript.end_theme_style();
}

pub(crate) fn append_runtime_notification(transcript: &mut Transcript, text: &str) {
    transcript.separate_message();
    transcript.push_theme_style("customMessageLabel", None, "[runtime] ");
    transcript.push_theme_style(
        "customMessageText",
        None,
        &crate::sanitize_terminal_text(text),
    );
    transcript.push_str("\n");
}
