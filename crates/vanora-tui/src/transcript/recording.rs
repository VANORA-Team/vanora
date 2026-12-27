//! Appending to the transcript: text, markers, tool calls, images and history.

use super::*;

impl Transcript {
    /// Records a local notice at the end of the output received so far.
    pub(crate) fn anchor_notice(&mut self, foreground: &'static str, message: String) {
        self.stream_notices.push(StreamNotice {
            offset: self.text.len(),
            foreground,
            message,
        });
        self.note_text_change();
    }

    /// Where the local notices sit in the text, sorted, one entry per notice.
    pub(crate) fn notice_offsets(&self) -> Vec<usize> {
        let len = self.text.len();
        let mut offsets = self
            .stream_notices
            .iter()
            .map(|notice| notice.offset.min(len))
            .collect::<Vec<_>>();
        offsets.sort_unstable();
        offsets
    }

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
        // A retry or a correction removes only the model output, so the notices it streamed
        // past stay at the point where the replacement starts.
        for notice in &mut self.stream_notices {
            notice.offset = notice.offset.min(len);
        }
        let removed = len..self.text.len();
        self.text.truncate(len);
        self.note_text_rewrite(removed, 0);
    }

    /// Replaces an already escaped piece and reopens the affected render blocks.
    pub(crate) fn replace_escaped_text(&mut self, range: std::ops::Range<usize>, value: &str) {
        self.shift_notices(range.clone(), value.len());
        self.text.replace_range(range.clone(), value);
        self.note_text_rewrite(range, value.len());
    }

    /// Replaces a range of transcript text, clamping notices inside it to its start and moving
    /// later notices by the length change.
    pub(crate) fn replace_text_range(&mut self, range: std::ops::Range<usize>, value: &str) {
        let start = range.start.min(self.text.len());
        let end = range.end.min(self.text.len());
        if start > end {
            return;
        }
        for notice in &mut self.stream_notices {
            if notice.offset > start && notice.offset < end {
                notice.offset = start;
            } else if notice.offset >= end {
                notice.offset = start + value.len() + (notice.offset - end);
            }
        }
        self.text.replace_range(start..end, value);
        self.note_text_rewrite(start..end, value.len());
    }

    /// Moves the notices past `range` the way the text around them moved.
    fn shift_notices(&mut self, range: std::ops::Range<usize>, inserted: usize) {
        let start = range.start;
        let end = range.end;
        let shift = |offset: usize| {
            if offset < start {
                offset
            } else {
                start + inserted + offset.saturating_sub(end)
            }
        };
        for notice in &mut self.stream_notices {
            notice.offset = shift(notice.offset);
        }
    }

    pub(super) fn note_text_rewrite(&mut self, removed: std::ops::Range<usize>, inserted: usize) {
        let len = removed.start;
        self.note_text_change();
        self.source_edits.push(SourceEdit {
            revision: self.text_revision,
            removed,
            inserted,
        });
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
        const PREFIXES: [&str; 7] = [
            TOOL_DETAIL_MARKER_PREFIX,
            BASH_BLOCK_MARKER_PREFIX,
            LIVE_BASH_MARKER,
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

    pub(crate) fn start_assistant_block(&mut self, needs_spacer: &mut bool) {
        if std::mem::take(needs_spacer) {
            self.separate_message();
        } else if self.ends_with(MARKDOWN_END_MARKER) {
            self.push('\n');
        }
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
        self.text.push_str(&bash_block_marker(id));
        self.text.push('\n');
        self.note_text_change();
    }

    fn append_live_bash_marker(&mut self) {
        self.text.push('\n');
        self.text.push_str(LIVE_BASH_MARKER);
        self.text.push('\n');
        self.note_text_change();
    }

    /// Re-appends the running `!` command marker after a rewrite dropped it.
    pub(crate) fn restore_live_bash_marker(&mut self) {
        if self.live_bash.is_some() && !self.text.contains(LIVE_BASH_MARKER) {
            self.live_bash_revision = self.live_bash_revision.wrapping_add(1);
            self.append_live_bash_marker();
        }
    }

    /// Places the running `!` command in the transcript where it started, so its output streams
    /// in place instead of occupying a separate region after the history.
    pub(crate) fn start_live_bash(
        &mut self,
        command: String,
        exclude_from_context: bool,
        cancel_key: String,
        spinner_frame: usize,
    ) -> Option<(usize, usize)> {
        let replacement = if self.live_bash.is_some() {
            self.cancel_live_bash()
        } else {
            None
        };
        self.live_bash = Some(LiveBash {
            command,
            output: String::new(),
            exclude_from_context,
            cancel_key,
            spinner_frame,
        });
        self.live_bash_revision = self.live_bash_revision.wrapping_add(1);
        self.append_live_bash_marker();
        replacement
    }

    pub(crate) fn append_live_bash_output(&mut self, chunk: &str) {
        {
            let Some(bash) = self.live_bash.as_mut() else {
                return;
            };
            bash.output.push_str(chunk);
            while bash.output.len() > MAX_LIVE_BASH_BYTES {
                let drain = bash.output.len() - MAX_LIVE_BASH_BYTES;
                let boundary = bash
                    .output
                    .char_indices()
                    .map(|(index, _)| index)
                    .find(|index| *index >= drain)
                    .unwrap_or(bash.output.len());
                bash.output.drain(..boundary);
            }
            let newlines = bash.output.bytes().filter(|byte| *byte == b'\n').count();
            if newlines > MAX_LIVE_BASH_LINES {
                let skip = newlines - MAX_LIVE_BASH_LINES;
                let mut seen = 0;
                let mut start = 0;
                for (index, character) in bash.output.char_indices() {
                    if character == '\n' {
                        seen += 1;
                        if seen == skip {
                            start = index + 1;
                            break;
                        }
                    }
                }
                bash.output.drain(..start);
            }
        }
        self.live_bash_revision = self.live_bash_revision.wrapping_add(1);
    }

    pub(crate) fn set_live_bash_spinner(&mut self, spinner_frame: usize) {
        let changed = self
            .live_bash
            .as_mut()
            .is_some_and(|bash| bash.spinner_frame != spinner_frame);
        if changed {
            if let Some(bash) = self.live_bash.as_mut() {
                bash.spinner_frame = spinner_frame;
            }
            self.live_bash_revision = self.live_bash_revision.wrapping_add(1);
        }
    }

    /// Turns the live command's marker into its finished block at the same position.
    pub(crate) fn finish_live_bash(&mut self, block: BashBlock) -> Option<(usize, usize)> {
        self.live_bash = None;
        self.live_bash_revision = self.live_bash_revision.wrapping_add(1);
        self.next_bash_id = self.next_bash_id.saturating_add(1).max(1);
        let id = self.next_bash_id;
        self.bash_blocks.insert(id, block);
        if let Some(at) = self.text.find(LIVE_BASH_MARKER) {
            let end = at + LIVE_BASH_MARKER.len();
            let marker = bash_block_marker(id);
            let new_end = at + marker.len();
            self.replace_text_range(at..end, &marker);
            Some((end, new_end))
        } else {
            self.text.push('\n');
            self.text.push_str(&bash_block_marker(id));
            self.text.push('\n');
            self.note_text_change();
            None
        }
    }

    /// Drops the live command's box when no result will replace it.
    pub(crate) fn cancel_live_bash(&mut self) -> Option<(usize, usize)> {
        self.live_bash = None;
        self.live_bash_revision = self.live_bash_revision.wrapping_add(1);
        let at = self.text.find(LIVE_BASH_MARKER)?;
        let marker_end = at + LIVE_BASH_MARKER.len();
        let after = marker_end + usize::from(self.text[marker_end..].starts_with('\n'));
        let tail = self.text[after..].trim_matches('\n').is_empty();
        if tail {
            let start = if at > 0 && self.text.as_bytes()[at - 1] == b'\n' {
                at - 1
            } else {
                at
            };
            let len = self.text.len();
            self.replace_text_range(start..len, "");
            Some((len, start))
        } else {
            self.replace_text_range(at..after, "");
            Some((after, at))
        }
    }

    fn append_tool_marker_at_end(&mut self, detail_id: u64) -> usize {
        let mut leading = 0;
        for _ in trailing_newlines(&self.text)..separating_newlines(&self.text) {
            self.text.push('\n');
            leading += 1;
        }
        self.text.push_str(&tool_detail_marker(detail_id));
        self.text.push('\n');
        self.note_text_change();
        leading
    }

    fn insert_streaming_tool_detail(&mut self, name: String, input: Value) -> u64 {
        self.next_detail_id = self.next_detail_id.saturating_add(1).max(1);
        let detail_id = self.next_detail_id;
        self.tool_details.insert(
            detail_id,
            ToolCallDetails {
                name,
                input,
                session_command: None,
                output: None,
                output_newlines: 0,
                preview_details: None,
                result_details: None,
                finished: false,
                streaming: true,
                arguments_pending: true,
                output_truncated: false,
                image_previews: Vec::new(),
                is_error: false,
                duration_ms: None,
                awaiting_call_header: false,
                cold_payload: None,
            },
        );
        detail_id
    }

    /// Starts painting a tool call the model is writing inside the transcript at this point.
    pub(crate) fn start_streaming_tool_call(
        &mut self,
        content_index: usize,
        id: String,
        name: String,
        arguments: String,
    ) {
        if let Some(previous) = self.streaming_tool_calls.remove(&content_index) {
            let still_streaming = self
                .tool_details
                .get(&previous.detail_id)
                .is_some_and(|detail| detail.streaming);
            if still_streaming {
                self.remove_streaming_tool(previous.detail_id, previous.leading_newlines);
            }
        }
        let input = crate::partial_tool_input(&arguments);
        let detail_id = self.insert_streaming_tool_detail(name.clone(), input);
        let leading_newlines = self.append_tool_marker_at_end(detail_id);
        if !id.is_empty() {
            self.call_detail_ids.insert(id.clone(), detail_id);
        }
        self.streaming_tool_calls.insert(
            content_index,
            StreamingToolCall {
                id,
                name,
                arguments,
                complete: false,
                detail_id,
                leading_newlines,
            },
        );
        self.note_detail_change(detail_id);
    }

    pub(crate) fn append_streaming_tool_arguments(&mut self, content_index: usize, delta: &str) {
        if delta.is_empty() {
            return;
        }
        let detail_id = {
            let Some(call) = self.streaming_tool_calls.get_mut(&content_index) else {
                return;
            };
            call.arguments.push_str(delta);
            call.detail_id
        };
        self.note_detail_change(detail_id);
    }

    pub(crate) fn finish_streaming_tool_call(
        &mut self,
        content_index: usize,
        id: String,
        name: String,
        arguments: Value,
    ) {
        let raw = serde_json::to_string(&arguments).unwrap_or_else(|_| "{}".to_owned());
        self.finish_streaming_tool_call_raw(content_index, id, name, &raw);
    }

    pub(crate) fn finish_streaming_tool_call_raw(
        &mut self,
        content_index: usize,
        id: String,
        name: String,
        arguments: &str,
    ) {
        let (previous_id, detail_id) = {
            let Some(call) = self.streaming_tool_calls.get_mut(&content_index) else {
                return;
            };
            let previous_id = call.id.clone();
            call.id = id.clone();
            call.name = name.clone();
            call.arguments = arguments.to_owned();
            call.complete = true;
            (previous_id, call.detail_id)
        };
        if !previous_id.is_empty() && previous_id != id {
            self.call_detail_ids.remove(&previous_id);
        }
        let input = crate::partial_tool_input(arguments);
        if let Some(detail) = self.tool_details.get_mut(&detail_id) {
            detail.name = name;
            detail.input = input;
            detail.arguments_pending = false;
            detail.preview_details = None;
        }
        if !id.is_empty() {
            self.call_detail_ids.insert(id, detail_id);
        }
        self.note_detail_change(detail_id);
    }

    fn take_streaming_call_by_id(&mut self, call_id: &str) -> Option<u64> {
        if call_id.is_empty() {
            return None;
        }
        let index = self
            .streaming_tool_calls
            .iter()
            .find(|(_, call)| call.id == call_id)
            .map(|(index, _)| *index)?;
        let call = self.streaming_tool_calls.remove(&index)?;
        Some(call.detail_id)
    }

    fn take_streaming_call_for_start(&mut self, call_id: &str, name: &str) -> Option<u64> {
        let index = if call_id.is_empty() {
            self.streaming_tool_calls
                .iter()
                .find(|(_, call)| call.name == name || call.id.is_empty())
                .map(|(index, _)| *index)
        } else {
            self.streaming_tool_calls
                .iter()
                .find(|(_, call)| call.id == call_id || (call.id.is_empty() && call.name == name))
                .map(|(index, _)| *index)
        }?;
        let call = self.streaming_tool_calls.remove(&index)?;
        Some(call.detail_id)
    }

    fn remove_streaming_tool(&mut self, detail_id: u64, leading_newlines: usize) {
        self.remove_tool_marker(detail_id, leading_newlines);
        self.tool_details.remove(&detail_id);
        self.detail_revisions.remove(&detail_id);
        self.tool_order.retain(|id| *id != detail_id);
        self.call_detail_ids.retain(|_, id| *id != detail_id);
    }

    fn remove_tool_marker(&mut self, detail_id: u64, leading_newlines: usize) {
        let marker = tool_detail_marker(detail_id);
        let Some(at) = self.text.find(&marker) else {
            return;
        };
        let marker_end = at + marker.len();
        let mut end = marker_end + usize::from(self.text[marker_end..].starts_with('\n'));
        let mut start = at;
        let tail = self.text[end..].trim_matches('\n').is_empty();
        if tail {
            let mut remaining = leading_newlines;
            while remaining > 0 && start > 0 && self.text.as_bytes()[start - 1] == b'\n' {
                start -= 1;
                remaining -= 1;
            }
            end = self.text.len();
        }
        self.replace_text_range(start..end, "");
    }

    /// Drops every streamed tool call the runtime never took over, removing its marker and detail.
    pub(crate) fn clear_streaming_tool_calls(&mut self) {
        let calls = std::mem::take(&mut self.streaming_tool_calls);
        for (_, call) in calls {
            if self
                .tool_details
                .get(&call.detail_id)
                .is_some_and(|detail| detail.streaming)
            {
                self.remove_streaming_tool(call.detail_id, call.leading_newlines);
            }
        }
    }

    pub(crate) fn record_tool_start(&mut self, call_id: String, name: String, input: Value) {
        self.interrupted_notice_shown = false;
        let session_command = (name == "write_stdin")
            .then(|| input.get("sessionId").and_then(Value::as_str))
            .flatten()
            .and_then(|session_id| self.process_commands.get(session_id).cloned());
        let streaming_id = self.take_streaming_call_for_start(&call_id, &name);
        let existing = streaming_id.or_else(|| self.call_detail_ids.get(&call_id).copied());
        let detail_id = match existing {
            Some(detail_id) => {
                if !call_id.is_empty() {
                    self.call_detail_ids.insert(call_id.clone(), detail_id);
                }
                if !self.tool_order.contains(&detail_id) {
                    self.tool_order.push(detail_id);
                }
                detail_id
            }
            None => {
                self.next_detail_id = self.next_detail_id.saturating_add(1).max(1);
                let detail_id = self.next_detail_id;
                self.tool_details.insert(
                    detail_id,
                    ToolCallDetails {
                        name: name.clone(),
                        input: input.clone(),
                        session_command: session_command.clone(),
                        output: None,
                        output_newlines: 0,
                        preview_details: None,
                        result_details: None,
                        finished: false,
                        streaming: false,
                        arguments_pending: false,
                        output_truncated: false,
                        image_previews: Vec::new(),
                        is_error: false,
                        duration_ms: None,
                        awaiting_call_header: false,
                        cold_payload: None,
                    },
                );
                if !call_id.is_empty() {
                    self.call_detail_ids.insert(call_id.clone(), detail_id);
                }
                self.tool_order.push(detail_id);
                // A card always starts after one blank row, whether it follows text, a thinking
                // block or a user message: its top border never touches the row above it. A card
                // ends on a blank row of its own, so one that follows another card needs no more.
                self.append_tool_marker_at_end(detail_id);
                detail_id
            }
        };

        if let Some(detail) = self.tool_details.get_mut(&detail_id) {
            detail.name = name;
            detail.input = input;
            detail.streaming = false;
            detail.arguments_pending = false;
            detail.preview_details = None;
            if session_command.is_some() {
                detail.session_command = session_command;
            }
        }
        self.note_detail_change(detail_id);
    }

    /// Creates a placeholder tool card for a `tool_result` whose matching `assistant` call sits in
    /// an unloaded older history page, so prepending that page merges the call header into place.
    pub(crate) fn record_orphan_tool_result_placeholder(&mut self, call_id: String, name: String) {
        if call_id.is_empty() || self.call_detail_ids.contains_key(&call_id) {
            return;
        }
        self.next_detail_id = self.next_detail_id.saturating_add(1).max(1);
        let detail_id = self.next_detail_id;
        self.tool_details.insert(
            detail_id,
            ToolCallDetails {
                name,
                input: json!({}),
                session_command: None,
                output: None,
                output_newlines: 0,
                preview_details: None,
                result_details: None,
                finished: false,
                streaming: false,
                arguments_pending: false,
                output_truncated: false,
                image_previews: Vec::new(),
                is_error: false,
                duration_ms: None,
                awaiting_call_header: true,
                cold_payload: None,
            },
        );
        self.call_detail_ids.insert(call_id, detail_id);
        self.tool_order.push(detail_id);
        self.append_tool_marker_at_end(detail_id);
        self.note_detail_change(detail_id);
    }

    pub(crate) fn record_tool_preview(&mut self, call_id: &str, details: Value) -> bool {
        let Some(detail_id) = self.call_detail_ids.get(call_id).copied() else {
            return false;
        };
        let Some(detail) = self.tool_details.get_mut(&detail_id) else {
            return false;
        };
        // A patch previews the changes it is about to write, exactly as an edit
        // does, so the card shows the same files before and after the call.
        if !matches!(detail.name.as_str(), "edit" | "apply_patch") || detail.finished {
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
        let detail_id = match self.call_detail_ids.get(call_id).copied() {
            Some(detail_id) => Some(detail_id),
            None if call_id.is_empty() => self.take_streaming_call_for_start("", ""),
            None => self.take_streaming_call_by_id(call_id),
        };
        let Some(detail_id) = detail_id else {
            return false;
        };
        if self.tool_details.contains_key(&detail_id) && !self.tool_order.contains(&detail_id) {
            self.tool_order.push(detail_id);
        }
        let (bash_session, write_stdin_settlement) = {
            let Some(detail) = self.tool_details.get_mut(&detail_id) else {
                return false;
            };
            detail.unpack_in_place();
            detail.streaming = false;
            detail.arguments_pending = false;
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
                    detail.preview_details = result_details.clone();
                }
                detail.result_details = None;
            } else {
                detail.preview_details = None;
                detail.result_details = result_details.clone();
            }
            if detail.name == "write_stdin" && detail.session_command.is_none() {
                detail.session_command = detail
                    .input
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .and_then(|id| self.process_commands.get(id).cloned());
            }
            detail.finished = true;
            detail.output_truncated = false;
            detail.is_error = is_error;
            detail.duration_ms = duration_ms;

            let bash_session = (detail.name == "bash")
                .then(|| {
                    let session_id = result_details
                        .as_ref()?
                        .get("sessionId")
                        .and_then(Value::as_str)?;
                    let command = detail.input.get("command").and_then(Value::as_str)?;
                    Some((session_id.to_owned(), command.to_owned()))
                })
                .flatten();
            let write_stdin_settlement = (detail.name == "write_stdin")
                .then(|| {
                    let details = result_details.as_ref()?;
                    if details.get("status").and_then(Value::as_str) != Some("exited") {
                        return None;
                    }
                    let session_id = details.get("sessionId").and_then(Value::as_str)?.to_owned();
                    let exit_code = details.get("exitCode").and_then(Value::as_i64);
                    let timed_out = details
                        .get("timedOut")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let terminate = detail
                        .input
                        .get("terminate")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    Some((
                        session_id,
                        exit_code,
                        timed_out,
                        timed_out || (!terminate && exit_code != Some(0)),
                    ))
                })
                .flatten();
            (bash_session, write_stdin_settlement)
        };
        self.note_detail_change(detail_id);

        if let Some((session_id, command)) = bash_session {
            self.process_commands
                .insert(session_id.clone(), command.clone());
            let mut touched = Vec::new();
            for (&other_id, other) in &mut self.tool_details {
                if other.name == "write_stdin"
                    && other.session_command.is_none()
                    && other.input.get("sessionId").and_then(Value::as_str)
                        == Some(session_id.as_str())
                {
                    other.session_command = Some(command.clone());
                    touched.push(other_id);
                }
            }
            for other_id in touched {
                self.note_detail_change(other_id);
            }
        }

        if let Some((session_id, exit_code, timed_out, failed)) = write_stdin_settlement {
            self.settle_bash_cards(&session_id, exit_code, timed_out, failed, None);
        }
        self.compact_aged_tool_details();
        true
    }

    /// Compress aged finished tool cards (everything older than the newest
    /// [`HOT_RECENT_TOOL_DETAILS`] cards) using fast zstd framing to keep long-turn heap bounded.
    pub(crate) fn compact_aged_tool_details(&mut self) {
        let cold_end = self
            .tool_order
            .len()
            .saturating_sub(HOT_RECENT_TOOL_DETAILS);
        for &detail_id in &self.tool_order[..cold_end] {
            if let Some(detail) = self.tool_details.get_mut(&detail_id) {
                detail.pack_cold();
            }
        }
    }

    /// A command and its earlier input or output calls can all report the same running session.
    /// Only the launch card receives the final preview. Each read keeps its own output.
    fn settle_bash_cards(
        &mut self,
        session_id: &str,
        exit_code: Option<i64>,
        timed_out: bool,
        failed: bool,
        preview_output: Option<&str>,
    ) -> bool {
        let mut touched = Vec::new();
        for (&detail_id, detail) in &mut self.tool_details {
            if !detail.finished || !matches!(detail.name.as_str(), "bash" | "write_stdin") {
                continue;
            }
            if detail.is_cold() {
                continue;
            }
            let Some(details) = detail.result_details.as_mut() else {
                continue;
            };
            if details.get("sessionId").and_then(Value::as_str) != Some(session_id) {
                continue;
            }
            // A completed stop or read already has its own outcome, including a successful
            // termination even when the process itself exited with a signal.
            if detail.name == "write_stdin"
                && details.get("status").and_then(Value::as_str) != Some("running")
            {
                continue;
            }
            let mut changed = false;
            if details.get("status").and_then(Value::as_str) != Some("exited") {
                details["status"] = serde_json::json!("exited");
                changed = true;
            }
            let exit_value = match exit_code {
                Some(code) => serde_json::json!(code),
                None => Value::Null,
            };
            if details.get("exitCode") != Some(&exit_value) {
                details["exitCode"] = exit_value;
                changed = true;
            }
            if timed_out && details.get("timedOut").and_then(Value::as_bool) != Some(true) {
                details["timedOut"] = serde_json::json!(true);
                changed = true;
            }
            if detail.is_error != failed {
                detail.is_error = failed;
                changed = true;
            }
            if detail.name == "bash"
                && let Some(preview) = preview_output.filter(|text| !text.trim().is_empty())
            {
                let current = detail.output.as_deref().unwrap_or_default();
                let placeholder =
                    current.trim().is_empty() || current.starts_with("(no output yet)");
                if placeholder {
                    detail.output_newlines = preview.bytes().filter(|byte| *byte == b'\n').count();
                    detail.output = Some(preview.to_owned());
                    changed = true;
                }
            }
            if changed {
                touched.push(detail_id);
            }
        }
        let any = !touched.is_empty();
        for detail_id in touched {
            self.note_detail_change(detail_id);
        }
        any
    }

    pub(crate) fn sync_background_processes(
        &mut self,
        processes: &[vanora_core::runtime::BackgroundProcessSnapshot],
    ) -> bool {
        let mut changed = false;
        for process in processes {
            if !self.process_commands.contains_key(&process.session_id)
                && !process.command.is_empty()
            {
                self.process_commands
                    .insert(process.session_id.clone(), process.command.clone());
            }
            if !process.is_running() {
                changed |= self.settle_bash_cards(
                    &process.session_id,
                    process.exit_code.map(i64::from),
                    process.timed_out,
                    process.is_failed(),
                    Some(&process.output_preview),
                );
            }
        }
        changed
    }

    pub(crate) fn sync_subagent_runs(
        &mut self,
        runs: &[vanora_core::runtime::BackgroundSubagentSnapshot],
    ) -> bool {
        let mut touched = Vec::new();
        for (&detail_id, detail) in &mut self.tool_details {
            if detail.name != "agent" || !detail.finished || detail.is_cold() {
                continue;
            }
            let Some(details) = detail.result_details.as_mut() else {
                continue;
            };
            let Some(task_id) = details
                .get("taskId")
                .and_then(Value::as_str)
                .map(str::to_owned)
            else {
                continue;
            };
            let Some(run) = runs.iter().find(|run| run.task_id == task_id) else {
                continue;
            };
            let status_str = match run.status {
                vanora_core::runtime::BackgroundSubagentStatus::Running => "running",
                vanora_core::runtime::BackgroundSubagentStatus::Cancelling => "cancelling",
                vanora_core::runtime::BackgroundSubagentStatus::Completed => "completed",
                vanora_core::runtime::BackgroundSubagentStatus::Failed => "failed",
                vanora_core::runtime::BackgroundSubagentStatus::Cancelled => "cancelled",
                vanora_core::runtime::BackgroundSubagentStatus::Interrupted => "interrupted",
            };
            let mut changed = false;
            if details.get("status").and_then(Value::as_str) != Some(status_str) {
                details["status"] = serde_json::json!(status_str);
                changed = true;
            }
            let failed = run.status == vanora_core::runtime::BackgroundSubagentStatus::Failed;
            if detail.is_error != failed {
                detail.is_error = failed;
                changed = true;
            }
            if changed {
                touched.push(detail_id);
            }
        }
        let any = !touched.is_empty();
        for detail_id in touched {
            self.note_detail_change(detail_id);
        }
        any
    }

    pub(crate) fn sync_workflow_runs(
        &mut self,
        runs: &[vanora_core::runtime::WorkflowRunSnapshot],
    ) -> bool {
        let mut touched = Vec::new();
        for (&detail_id, detail) in &mut self.tool_details {
            if detail.name != "workflow" || !detail.finished || detail.is_cold() {
                continue;
            }
            let Some(details) = detail.result_details.as_mut() else {
                continue;
            };
            let Some(run_id) = details
                .get("run_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
            else {
                continue;
            };
            let Some(workflow) = runs.iter().find(|workflow| workflow.id == run_id) else {
                continue;
            };
            let status_str = if workflow.queued {
                "queued"
            } else if workflow.running {
                "running"
            } else if workflow.cancelled {
                "cancelled"
            } else if workflow.failed {
                "failed"
            } else {
                "completed"
            };
            let mut changed = false;
            if details.get("status").and_then(Value::as_str) != Some(status_str) {
                details["status"] = serde_json::json!(status_str);
                changed = true;
            }
            if detail.is_error != workflow.failed {
                detail.is_error = workflow.failed;
                changed = true;
            }
            if changed {
                touched.push(detail_id);
            }
        }
        let any = !touched.is_empty();
        for detail_id in touched {
            self.note_detail_change(detail_id);
        }
        any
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
        detail.image_previews.push(ImagePreview::from_block(
            first_image,
            image_width_cells,
            &mut self.image_rasters,
        ));
        let mut rendered_previews = 1usize;
        let per_result_limit = MAX_TOOL_IMAGE_PREVIEWS.min(available_previews);
        for image in images.by_ref().take(per_result_limit.saturating_sub(1)) {
            detail.image_previews.push(ImagePreview::from_block(
                image,
                image_width_cells,
                &mut self.image_rasters,
            ));
            rendered_previews = rendered_previews.saturating_add(1);
        }
        if images.next().is_some() {
            detail.image_previews.push(ImagePreview::notice(format!(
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
            self.inline_previews.push(ImagePreview::from_block(
                image,
                image_width_cells,
                &mut self.image_rasters,
            ));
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
                && self
                    .tool_details
                    .get(&detail_id)
                    .is_some_and(|detail| !detail.streaming)
                && !self.tool_order.contains(&detail_id)
            {
                self.tool_order.push(detail_id);
            }
            rest = &marker_body[marker_end + TOOL_DETAIL_MARKER_SUFFIX.len_utf8()..];
        }
    }

    /// Puts the saved conversation in front of all this transcript holds, which is what arrived
    /// while the history loaded: the output of a run, and local notices.
    pub(crate) fn prepend_history(&mut self, history: Transcript) {
        self.prepend_history_at(history, None);
    }

    /// [`Transcript::prepend_history`], and where byte `anchor` of `history`'s text lands in this
    /// transcript's text once merged.
    ///
    /// The merge renumbers the markers in the history's text, which can change its length, so
    /// the anchor moves by the renumbering of the text before it. `anchor` sits between two
    /// entries, so no marker straddles it.
    pub(crate) fn prepend_history_at(
        &mut self,
        mut history: Transcript,
        anchor: Option<usize>,
    ) -> Option<usize> {
        if !self.image_previews_enabled {
            history.clear_image_previews();
        }
        // A tab that opens a running conversation reads the run's replay and the saved history
        // separately, so the replay can already have started a tool that a saved message called.
        // That card holds the call's live state: move it to the call's place in the history
        // instead of showing the call twice. Any text still streaming follows these cards, so
        // the caller's offset shift by the net length change stays right.
        let mut replayed = HashMap::new();
        for (call_id, old_id) in &history.call_detail_ids {
            if let Some(&live_id) = self.call_detail_ids.get(call_id) {
                replayed.insert(*old_id, live_id);
                let marker = format!("{}\n", tool_detail_marker(live_id));
                if let Some(at) = self.text.find(&marker) {
                    self.text.replace_range(at..at + marker.len(), "");
                }
            }
        }
        let history_image_preview_count = history.image_preview_count;
        let raster_offset = self.image_rasters.len();
        let kept_rasters = MAX_TRANSCRIPT_IMAGE_PREVIEWS
            .saturating_sub(raster_offset)
            .min(history.image_rasters.len());
        self.image_rasters
            .extend(history.image_rasters.into_iter().take(kept_rasters));
        for preview in history.inline_previews.iter_mut().chain(
            history
                .tool_details
                .values_mut()
                .flat_map(|detail| &mut detail.image_previews),
        ) {
            preview.remap_raster(raster_offset, kept_rasters);
        }
        let mut detail_ids = HashMap::new();
        let mut merged_live_ids = Vec::new();
        for (old_id, mut detail) in history.tool_details {
            if let Some(&live_id) = replayed.get(&old_id) {
                if let Some(live_detail) = self.tool_details.get_mut(&live_id)
                    && live_detail.awaiting_call_header
                {
                    detail.unpack_in_place();
                    live_detail.unpack_in_place();
                    live_detail.name = detail.name;
                    live_detail.input = detail.input;
                    if live_detail.session_command.is_none() {
                        live_detail.session_command = detail.session_command;
                    }
                    if live_detail.preview_details.is_none() {
                        live_detail.preview_details = detail.preview_details;
                    }
                    if live_detail.name == "edit"
                        && !live_detail.is_error
                        && live_detail.preview_details.is_none()
                        && live_detail
                            .result_details
                            .as_ref()
                            .is_some_and(|d| d.get("diff").and_then(Value::as_str).is_some())
                    {
                        live_detail.preview_details = live_detail.result_details.take();
                    }
                    if live_detail.name == "write_stdin" && live_detail.session_command.is_none() {
                        live_detail.session_command = live_detail
                            .input
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .and_then(|sid| {
                                history
                                    .process_commands
                                    .get(sid)
                                    .or_else(|| self.process_commands.get(sid))
                                    .cloned()
                            });
                    }
                    live_detail.awaiting_call_header = false;
                    merged_live_ids.push(live_id);
                }
                detail_ids.insert(old_id, live_id);
                continue;
            }
            self.next_detail_id = self.next_detail_id.saturating_add(1).max(1);
            let new_id = self.next_detail_id;
            detail_ids.insert(old_id, new_id);
            self.tool_details.insert(new_id, detail);
        }
        for live_id in merged_live_ids {
            self.note_detail_change(live_id);
        }
        for (call_id, old_id) in history.call_detail_ids {
            if let Some(new_id) = detail_ids.get(&old_id) {
                self.call_detail_ids.insert(call_id, *new_id);
            }
        }
        let mut bash_ids = HashMap::new();
        for (old_id, block) in history.bash_blocks {
            self.next_bash_id = self.next_bash_id.saturating_add(1).max(1);
            let new_id = self.next_bash_id;
            bash_ids.insert(old_id, new_id);
            self.bash_blocks.insert(new_id, block);
        }
        self.process_commands.extend(history.process_commands);
        let preview_offset = self.inline_previews.len();
        let history_preview_count = history.inline_previews.len();
        self.inline_previews.extend(history.inline_previews);
        // One pass renames every marker from the old numbering: renaming them one id at a time
        // copied the whole text per marker, and renamed again a marker whose new id another old
        // marker still had to give up.
        let mut history_text = renumber_transcript_markers(
            &history.text,
            &detail_ids,
            &bash_ids,
            preview_offset,
            history_preview_count,
        );
        // What was written first in an empty transcript lacks the blank row that separates it
        // from a message above it.
        if !self.text.is_empty() {
            let present = trailing_newlines(&history_text)
                + (self.text.len() - self.text.trim_start_matches('\n').len());
            for _ in present..separating_newlines(&history_text) {
                history_text.push('\n');
            }
        }
        let anchor = anchor
            .filter(|anchor| history.text.is_char_boundary(*anchor))
            .map(|anchor| {
                renumber_transcript_markers(
                    &history.text[..anchor],
                    &detail_ids,
                    &bash_ids,
                    preview_offset,
                    history_preview_count,
                )
                .len()
            });
        self.image_preview_count = self
            .image_preview_count
            .saturating_add(history_image_preview_count)
            .min(MAX_TRANSCRIPT_IMAGE_PREVIEWS);
        self.shift_notices(0..0, history_text.len());
        self.text.insert_str(0, &history_text);
        self.note_text_rewrite(0..0, history_text.len());
        self.drop_render_cache();
        self.rebuild_tool_order();
        self.compact_aged_tool_details();
        anchor
    }

    pub(crate) fn replace_history(&mut self, mut history: Transcript) {
        let image_previews_enabled = self.image_previews_enabled;
        let image_width_cells = self.image_width_cells;
        let live_bash = self.live_bash.take();
        let live_bash_revision = self.live_bash_revision;
        if !image_previews_enabled {
            history.clear_image_previews();
        }
        *self = history;
        self.image_previews_enabled = image_previews_enabled;
        self.image_width_cells = image_width_cells;
        self.stream_notices.clear();
        self.note_text_change();
        if let Some(bash) = live_bash {
            self.live_bash = Some(bash);
            self.live_bash_revision = live_bash_revision.wrapping_add(1);
            self.append_live_bash_marker();
        }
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

/// The newlines `text` has to end on for a blank row to separate it from what follows. A tool card
/// brings that row itself.
fn separating_newlines(text: &str) -> usize {
    if text.is_empty() {
        0
    } else if ends_with_tool_card(text) {
        1
    } else {
        2
    }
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
/// question panel, maybe in another peer, so this is where the reader sees what they answered.
pub(crate) fn append_deferred_answers(transcript: &mut Transcript, text: &str) -> bool {
    let Some((_, lines)) = vanora_core::protocol::ask::parse_deferred_answer_message(text) else {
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
    append_authored_user_transcript_message(transcript, None, false, text, image_marker);
}

pub(crate) fn append_authored_user_transcript_message(
    transcript: &mut Transcript,
    author: Option<&str>,
    is_chitchat: bool,
    text: &str,
    image_marker: &str,
) {
    transcript.interrupted_notice_shown = false;
    if !transcript.is_empty() {
        transcript.separate_message();
    }
    transcript.begin_theme_style("userMessageText", Some("userMessageBg"));
    transcript.begin_markdown();
    // pi's Markdown paddingY=1: the blank rows above and below the text belong to the message, so
    // they carry `userMessageBg` like the text does. The trailing blank row the block ends on sits
    // past the band, which is what separates the message from the output that follows it.
    let mut content = String::from("\n");
    if let Some(author) = author.filter(|name| !name.is_empty()) {
        let safe = crate::sanitize_single_line(author);
        content.push_str("**");
        content.push_str(&safe);
        content.push_str("**");
        if is_chitchat {
            content.push_str(" *(chat)*");
        }
        content.push('\n');
    }
    content.push_str(text);
    content.push_str(image_marker);
    // The message ends on a blank band row of its own; the row past the band separates it from
    // the output below, the way pi's Markdown padding sits inside the message.
    content.push_str("\n\n");
    transcript.push_str(&content);
    transcript.end_markdown();
    transcript.end_theme_style();
}

const PROCESS_FINISHED: &str = "Background process finished:";

/// The original tool result records the handoff. When replaying a session, the subsequent
/// completion notification may be the only record of the command's exit.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProcessExit {
    session_id: String,
    status: BackgroundProcessStatus,
    exit_code: Option<i32>,
    #[serde(default)]
    timed_out: bool,
    #[serde(default)]
    output: String,
}

/// Whether `text` is an internal model-wakeup notification whose status is already reflected by
/// background tool cards and `/sidebar`.
pub(crate) fn is_internal_runtime_notification(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with(PROCESS_FINISHED)
        || trimmed.starts_with("Background subagent task ")
        || trimmed.starts_with("Workflow ")
        || trimmed.starts_with("A user-approved Host task has finished")
}

fn clean_team_notification_header(header: &str) -> String {
    let inner = header
        .trim()
        .strip_prefix('[')
        .unwrap_or(header)
        .strip_suffix(']')
        .unwrap_or(header)
        .trim();
    if let Some((prefix, paren)) = inner.rsplit_once(" (")
        && let Some(candidate) = paren.strip_suffix(')')
        && uuid::Uuid::parse_str(candidate).is_ok()
    {
        return crate::sanitize_single_line(prefix);
    }
    crate::sanitize_single_line(inner)
}

pub(crate) fn append_runtime_notification(transcript: &mut Transcript, text: &str) -> bool {
    if let Some(payload) = text.trim_start().strip_prefix(PROCESS_FINISHED) {
        if let Ok(exit) = serde_json::from_str::<ProcessExit>(payload)
            && exit.status == BackgroundProcessStatus::Exited
        {
            transcript.settle_bash_cards(
                &exit.session_id,
                exit.exit_code.map(i64::from),
                exit.timed_out,
                exit.timed_out || exit.exit_code != Some(0),
                Some(&exit.output),
            );
        }
        return false;
    }
    if text.trim().is_empty() || is_internal_runtime_notification(text) {
        return false;
    }
    transcript.interrupted_notice_shown = false;
    transcript.separate_message();
    let trimmed = text.trim_start();
    if trimmed.starts_with("[Team message")
        && let Some(close) = trimmed.find(']')
    {
        let header = clean_team_notification_header(&trimmed[..=close]);
        let body = trimmed[close + 1..].trim();
        transcript.push_theme_style("customMessageLabel", None, &format!("◆ {header}"));
        if !body.is_empty() {
            transcript.push_str("\n");
            transcript.push_theme_style(
                "customMessageText",
                None,
                &crate::sanitize_terminal_text(body),
            );
        }
    } else {
        transcript.push_theme_style(
            "customMessageText",
            None,
            &crate::sanitize_terminal_text(text.trim_end()),
        );
    }
    transcript.push_str("\n");
    true
}

pub(crate) fn append_interrupted_notice(transcript: &mut Transcript, detail: Option<&str>) -> bool {
    if transcript.interrupted_notice_shown {
        return false;
    }
    transcript.interrupted_notice_shown = true;
    transcript.separate_message();
    transcript.push_theme_style("warning", None, "■ Interrupted");
    if let Some(detail) = detail.map(crate::sanitize_single_line).filter(|text| {
        let lower = text.trim().to_ascii_lowercase();
        !lower.is_empty()
            && !matches!(
                lower.as_str(),
                "operation aborted"
                    | "request aborted"
                    | "aborted"
                    | "cancelled"
                    | "command aborted"
            )
    }) {
        transcript.push_theme_style("dim", None, &format!(" · {}", detail.trim()));
    }
    transcript.push_str("\n");
    true
}
