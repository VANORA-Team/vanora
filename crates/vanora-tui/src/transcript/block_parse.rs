//! Parsing transcript text into cached blocks.

use super::markdown_images::MarkdownImages;
use super::*;
use vanora_tui_sdk::markdown::RowMapping;

impl Transcript {
    /// All local notices clamped to `text.len()` and sorted by offset, keeping arrival order for
    /// ties.
    pub(super) fn sorted_notices(&self) -> Vec<(usize, &StreamNotice)> {
        let len = self.text.len();
        let mut notices = self
            .stream_notices
            .iter()
            .map(|notice| (notice.offset.min(len), notice))
            .collect::<Vec<_>>();
        notices.sort_by_key(|(offset, _)| *offset);
        notices
    }

    /// Parses the transcript text between `from` and `limit` into cached blocks, interleaving the
    /// exact local `notices` owned by this range.
    ///
    /// `split_blank_lines` ends a block at every markdown cut, a blank line outside a fence or a
    /// line inside one, which is what makes a streamed segment re-parse one block per frame
    /// instead of whole: the settled blocks are retained and only the block after the last cut is
    /// parsed again.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn parse_transcript_blocks_with_notices(
        &self,
        text: &str,
        from: usize,
        limit: usize,
        notices: &[(usize, &StreamNotice)],
        state: &mut TranscriptParseState,
        key: &RenderKey,
        split_blank_lines: bool,
        is_last: bool,
    ) -> Vec<(CachedBlock, MaterializedBlock)> {
        let limit = limit.min(text.len());
        if from > limit {
            return Vec::new();
        }
        // A local notice is a block of its own at the point of the text it was recorded at, so
        // the text is parsed up to each of them in turn.
        if notices.is_empty() {
            return self.parse_transcript_range(
                text,
                from,
                limit,
                state,
                key,
                split_blank_lines,
                is_last,
            );
        }
        let mut blocks = Vec::new();
        let mut segment = from;
        for &(offset, notice) in notices {
            let offset = offset.clamp(segment, limit);
            let range = self.parse_transcript_range(
                text,
                segment,
                offset,
                state,
                key,
                split_blank_lines,
                false,
            );
            blocks.extend(range);
            let rows = notice_rows(notice.foreground, &notice.message, key.width);
            blocks.push(CachedBlock::notice(rows, offset, state, key, false));
            segment = offset;
        }
        let tail = self.parse_transcript_range(
            text,
            segment,
            limit,
            state,
            key,
            split_blank_lines,
            is_last,
        );
        if tail.is_empty() {
            if is_last && let Some((last_block, last_mat)) = blocks.last_mut() {
                let content = std::mem::take(&mut last_mat.content);
                *last_mat = last_block.apply_wrapped(content, key.width, true);
            }
        } else {
            blocks.extend(tail);
        }
        blocks
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn parse_transcript_range(
        &self,
        text: &str,
        from: usize,
        limit: usize,
        state: &mut TranscriptParseState,
        key: &RenderKey,
        split_blank_lines: bool,
        is_last: bool,
    ) -> Vec<(CachedBlock, MaterializedBlock)> {
        let limit = limit.min(text.len());
        if from > limit {
            return Vec::new();
        }
        let mut blocks = Vec::new();
        let mut open: Option<OpenBlock> = None;
        let mut offset = from;
        while offset < limit {
            if state
                .thinking
                .current
                .is_some_and(|run| !key.shows_thinking_content(run))
            {
                // A notice or incremental cut interrupted a collapsed thinking run after its label
                // was painted. Suppress the rest of the run until its end marker arrives.
                let rest = &text[offset..limit];
                match rest.find(THINKING_END_MARKER) {
                    Some(end) => {
                        let start = transcript_block_start(&open, state);
                        let atom_end = offset + end + THINKING_END_MARKER.len();
                        let mut atom =
                            TranscriptAtom::new(offset, atom_end, TranscriptBlockKind::Thinking);
                        atom.summary_card = state.summary_card;
                        state.thinking.current = None;
                        state.in_markdown = false;
                        state.markdown = MarkdownLayout::default();
                        push_transcript_atom(&mut blocks, &mut open, start, atom, state, key);
                        offset = atom_end;
                        continue;
                    }
                    None => break,
                }
            }
            if state
                .summary_card
                .is_some_and(|card| !key.shows_summary_card_content(card))
            {
                let rest = &text[offset..limit];
                match rest.find(SUMMARY_CARD_END_MARKER) {
                    Some(end) => {
                        let start = transcript_block_start(&open, state);
                        let atom_end = offset + end + SUMMARY_CARD_END_MARKER.len();
                        let atom =
                            TranscriptAtom::new(offset, atom_end, TranscriptBlockKind::RawText);
                        state.summary_card = None;
                        state.in_markdown = false;
                        state.markdown = MarkdownLayout::default();
                        push_transcript_atom(&mut blocks, &mut open, start, atom, state, key);
                        offset = atom_end;
                        continue;
                    }
                    None => break,
                }
            }
            let content_width = transcript_content_width(key.width, state.in_user_message_band);
            let rest = &text[offset..limit];
            let marker = next_transcript_marker(rest);
            let segment_end = marker.map_or(limit, |(position, _)| offset + position);
            if segment_end > offset {
                let mut chunk_start = offset;
                let markdown_text = &text[offset..segment_end];
                let images = if state.in_markdown
                    && key.markdown_image_width.is_some()
                    && markdown_text.contains("![")
                {
                    self.markdown_images(key)
                } else {
                    None
                };
                // A markdown segment is split into lines and scanned once, however many chunks
                // it is rendered in.
                let normalized = state
                    .in_markdown
                    .then(|| vanora_tui_sdk::markdown::MarkdownText::new(markdown_text));
                let presentation = normalized.as_ref().map(|text| {
                    let source = widgets::markdown::sdk::MarkdownSource::new(
                        text,
                        state.thinking.current.is_some(),
                    )
                    .with_workspace_root(key.workspace_root.as_deref());
                    if images.is_some() {
                        source.locate_images()
                    } else {
                        source
                    }
                });
                let mut source: Option<widgets::markdown::sdk::Prepared<'_>> = None;
                let mut source_line = 0;
                // A chunk ends at a cut, so it is the whole of a markdown block and its rows do
                // not depend on the text after it.
                while chunk_start < segment_end {
                    let start = transcript_block_start(&open, state);
                    let kind = if state.in_markdown {
                        TranscriptBlockKind::Markdown
                    } else {
                        TranscriptBlockKind::RawText
                    };
                    let mut atom = TranscriptAtom::new(chunk_start, segment_end, kind);
                    atom.thinking_run = state.thinking.current;
                    atom.summary_card = state.summary_card;
                    let thinking = state.thinking.current.is_some();
                    let chunk_end = match &presentation {
                        Some(presentation) => {
                            // Preparing the segment adds its reference definitions to the layout,
                            // so it waits until the first chunk's block captured the layout it
                            // started from.
                            let source = source.get_or_insert_with(|| {
                                let prepared = presentation.prepare(&mut state.markdown);
                                if prepared.definitions_changed() {
                                    state.references_changed_at.get_or_insert(offset);
                                }
                                prepared
                            });
                            let (chunk_end, used_lines) = append_markdown_chunk(
                                &mut atom,
                                offset,
                                segment_end,
                                source,
                                source_line,
                                &mut state.markdown,
                                content_width,
                                thinking,
                                split_blank_lines,
                                images.map(|images| (images, markdown_text)),
                            );
                            source_line += used_lines;
                            chunk_end
                        }
                        None => append_transcript_piece(
                            &mut atom,
                            text,
                            chunk_start,
                            segment_end,
                            false,
                            &mut state.markdown,
                            content_width,
                            thinking,
                            split_blank_lines,
                        ),
                    };
                    atom.text_end = chunk_end;
                    push_transcript_atom(&mut blocks, &mut open, start, atom, state, key);
                    chunk_start = chunk_end;
                }
                offset = segment_end;
            }

            let Some((_, marker_kind)) = marker else {
                break;
            };
            let marker_start = offset;
            let marker_rest = &text[marker_start..limit];
            let start = transcript_block_start(&open, state);
            let kind = if state.in_markdown {
                TranscriptBlockKind::Markdown
            } else {
                TranscriptBlockKind::RawText
            };
            let mut atom = TranscriptAtom::new(marker_start, marker_start, kind);
            atom.thinking_run = state.thinking.current;
            atom.summary_card = state.summary_card;
            match marker_kind {
                TranscriptMarkerKind::MarkdownStart => {
                    append_markdown_closer(
                        &mut atom,
                        &state.markdown,
                        state.accumulated_ends_with_newline,
                    );
                    state.markdown = MarkdownLayout::default();
                    state.in_markdown = true;
                    atom.kind = TranscriptBlockKind::Markdown;
                    atom.text_end = marker_start + MARKDOWN_START_MARKER.len();
                }
                TranscriptMarkerKind::MarkdownEnd => {
                    append_markdown_closer(
                        &mut atom,
                        &state.markdown,
                        state.accumulated_ends_with_newline,
                    );
                    // An invisible closer can share a block with the prose after the run.
                    if atom.rows.is_empty() {
                        atom.thinking_run = None;
                    }
                    state.markdown = MarkdownLayout::default();
                    state.in_markdown = false;
                    atom.kind = TranscriptBlockKind::Markdown;
                    atom.text_end = marker_start + MARKDOWN_END_MARKER.len();
                }
                TranscriptMarkerKind::Tool => {
                    let marker_body = &marker_rest[TOOL_DETAIL_MARKER_PREFIX.len()..];
                    let Some(marker_end) = marker_body.find(TOOL_DETAIL_MARKER_SUFFIX) else {
                        // Unterminated marker: the rest of the text renders literally.
                        append_transcript_piece(
                            &mut atom,
                            marker_rest,
                            0,
                            marker_rest.len(),
                            state.in_markdown,
                            &mut state.markdown,
                            content_width,
                            state.thinking.current.is_some(),
                            false,
                        );
                        atom.text_end = limit;
                        push_transcript_atom(&mut blocks, &mut open, start, atom, state, key);
                        offset = limit;
                        continue;
                    };
                    let marker_id = &marker_body[..marker_end];
                    atom.text_end = marker_start
                        + TOOL_DETAIL_MARKER_PREFIX.len()
                        + marker_end
                        + TOOL_DETAIL_MARKER_SUFFIX.len_utf8();
                    if let Ok(detail_id) = marker_id.parse::<u64>() {
                        if let Some(detail) = self.tool_details.get(&detail_id) {
                            let revision =
                                self.detail_revisions.get(&detail_id).copied().unwrap_or(0);
                            if detail.streaming {
                                atom.kind = TranscriptBlockKind::StreamingTool;
                                atom.streaming_tool = Some((detail_id, revision));
                                if detail.arguments_pending {
                                    let arguments_len = self
                                        .streaming_tool_calls
                                        .values()
                                        .find(|call| call.detail_id == detail_id)
                                        .map_or(0, |call| call.arguments.len());
                                    let row = tool_call_being_written(
                                        &detail.name,
                                        arguments_len,
                                        key.width,
                                    );
                                    atom.append(&[row, widgets::text::line(Vec::new())]);
                                } else {
                                    let preview = if key.is_expanded(detail_id) {
                                        self.streaming_tool_calls
                                            .values()
                                            .find(|call| call.detail_id == detail_id)
                                            .map(|call| {
                                                serde_json::json!({
                                                    "arguments": crate::streaming_arguments_preview(&call.arguments)
                                                })
                                            })
                                    } else {
                                        None
                                    };
                                    let detail = detail.with_preview_details(preview);
                                    let card = widgets::tool_card::render_card(
                                        &detail,
                                        widgets::tool_card::CardView {
                                            show_details: key.is_expanded(detail_id),
                                            focused: false,
                                            viewport: None,
                                            viewport_focused: false,
                                            image_cell_size: key.image_cell_size,
                                        },
                                        key.width,
                                        key.workspace_root.as_deref(),
                                        &key.tool_details_key,
                                    );
                                    atom.append(&card.lines);
                                }
                            } else {
                                atom.kind = TranscriptBlockKind::Tool(detail_id);
                                let card = self.tool_card(detail_id, detail, key);
                                atom.tools.push(CachedToolDetail {
                                    id: detail_id,
                                    revision,
                                    line_offset: 0,
                                    rows: card.lines.len(),
                                    scrollable: card.scrollable,
                                    viewport: card.viewport,
                                });
                                atom.append(&card.lines);
                            }
                        } else {
                            atom.append(&widgets::text::raw_rows("[tool details unavailable]"));
                        }
                    } else {
                        atom.append(&widgets::text::raw_rows("[invalid tool details marker]"));
                    }
                }
                TranscriptMarkerKind::Bash => {
                    let marker_body = &marker_rest[BASH_BLOCK_MARKER_PREFIX.len()..];
                    let Some(marker_end) = marker_body.find(TOOL_DETAIL_MARKER_SUFFIX) else {
                        append_transcript_piece(
                            &mut atom,
                            marker_rest,
                            0,
                            marker_rest.len(),
                            state.in_markdown,
                            &mut state.markdown,
                            content_width,
                            state.thinking.current.is_some(),
                            false,
                        );
                        atom.text_end = limit;
                        push_transcript_atom(&mut blocks, &mut open, start, atom, state, key);
                        offset = limit;
                        continue;
                    };
                    let marker_id = &marker_body[..marker_end];
                    atom.text_end = marker_start
                        + BASH_BLOCK_MARKER_PREFIX.len()
                        + marker_end
                        + TOOL_DETAIL_MARKER_SUFFIX.len_utf8();
                    match marker_id
                        .parse::<u64>()
                        .ok()
                        .and_then(|id| self.bash_blocks.get(&id))
                    {
                        Some(block) => {
                            atom.kind = TranscriptBlockKind::Bash;
                            atom.append(&bash_block_rows(
                                block,
                                key.width,
                                key.all_tool_details_expanded,
                                &key.tool_details_key,
                            ));
                        }
                        None => atom.append(&widgets::text::raw_rows("[bash block unavailable]")),
                    }
                }
                TranscriptMarkerKind::LiveBash => {
                    atom.text_end = marker_start + LIVE_BASH_MARKER.len();
                    if let Some(bash) = self.live_bash.as_ref() {
                        atom.kind = TranscriptBlockKind::BashLive;
                        atom.live_bash_revision = self.live_bash_revision;
                        atom.append(&live_bash_rows(bash, key.width));
                    } else {
                        atom.append(&widgets::text::raw_rows("[bash block unavailable]"));
                    }
                }
                TranscriptMarkerKind::Image => {
                    let marker_body = &marker_rest[TRANSCRIPT_IMAGE_MARKER_PREFIX.len()..];
                    let Some(marker_end) = marker_body.find(TOOL_DETAIL_MARKER_SUFFIX) else {
                        // Unterminated marker: the rest of the text renders literally.
                        append_transcript_piece(
                            &mut atom,
                            marker_rest,
                            0,
                            marker_rest.len(),
                            state.in_markdown,
                            &mut state.markdown,
                            content_width,
                            state.thinking.current.is_some(),
                            false,
                        );
                        atom.text_end = limit;
                        push_transcript_atom(&mut blocks, &mut open, start, atom, state, key);
                        offset = limit;
                        continue;
                    };
                    atom.text_end = marker_start
                        + TRANSCRIPT_IMAGE_MARKER_PREFIX.len()
                        + marker_end
                        + TOOL_DETAIL_MARKER_SUFFIX.len_utf8();
                    match marker_body[..marker_end]
                        .parse::<usize>()
                        .ok()
                        .and_then(|index| self.inline_previews.get(index))
                    {
                        Some(preview) => {
                            atom.append(&preview.rows(content_width, key.image_cell_size));
                        }
                        None => {
                            atom.append(&widgets::text::raw_rows("[image preview unavailable]"))
                        }
                    }
                }
                TranscriptMarkerKind::ThinkingStart => {
                    atom.kind = TranscriptBlockKind::Thinking;
                    let run = state.thinking.runs;
                    state.thinking.runs += 1;
                    atom.thinking_run = Some(run);
                    state.thinking.current = Some(run);
                    if key.shows_thinking_content(run) {
                        atom.text_end = marker_start + THINKING_START_MARKER.len();
                    } else {
                        // A collapsed run renders as one row, so the whole run is consumed here.
                        atom.rows = vec![
                            widgets::text::thinking_label(),
                            widgets::text::line(Vec::new()),
                        ];
                        let after_start = &marker_rest[THINKING_START_MARKER.len()..];
                        atom.text_end = match after_start.find(THINKING_END_MARKER) {
                            Some(end) => {
                                state.thinking.current = None;
                                state.in_markdown = false;
                                state.markdown = MarkdownLayout::default();
                                marker_start
                                    + THINKING_START_MARKER.len()
                                    + end
                                    + THINKING_END_MARKER.len()
                            }
                            // Still streaming or split by a notice: keep `state.thinking.current`
                            // open so the rest of the run after `limit` stays hidden.
                            None => limit,
                        };
                    }
                }
                TranscriptMarkerKind::ThinkingEnd => {
                    atom.kind = TranscriptBlockKind::Thinking;
                    state.thinking.current = None;
                    atom.thinking_run = None;
                    atom.text_end = marker_start + THINKING_END_MARKER.len();
                }
                TranscriptMarkerKind::SummaryCardStart => {
                    let marker_body = &marker_rest[SUMMARY_CARD_START_MARKER_PREFIX.len()..];
                    let Some(marker_end) = marker_body.find(TOOL_DETAIL_MARKER_SUFFIX) else {
                        // Unterminated marker: the rest of the text renders literally.
                        append_transcript_piece(
                            &mut atom,
                            marker_rest,
                            0,
                            marker_rest.len(),
                            state.in_markdown,
                            &mut state.markdown,
                            content_width,
                            state.thinking.current.is_some(),
                            false,
                        );
                        atom.text_end = limit;
                        push_transcript_atom(&mut blocks, &mut open, start, atom, state, key);
                        offset = limit;
                        continue;
                    };
                    atom.text_end = marker_start
                        + SUMMARY_CARD_START_MARKER_PREFIX.len()
                        + marker_end
                        + TOOL_DETAIL_MARKER_SUFFIX.len_utf8();
                    match summary_card_from_marker(&marker_body[..marker_end]) {
                        Some(card) if key.shows_summary_card_content(card.id) => {
                            atom.summary_card = Some(card.id);
                            state.summary_card = Some(card.id);
                            atom.append(&summary_card_expanded_header_rows(&card));
                        }
                        Some(card) => {
                            // A collapsed card renders as its label and one summary row, so the
                            // whole card is consumed here.
                            atom.summary_card = Some(card.id);
                            state.summary_card = Some(card.id);
                            atom.append(&summary_card_collapsed_rows(&card, &key.tool_details_key));
                            let after_marker = &text[atom.text_end..limit];
                            atom.text_end = match after_marker.find(SUMMARY_CARD_END_MARKER) {
                                Some(end) => {
                                    state.summary_card = None;
                                    state.in_markdown = false;
                                    state.markdown = MarkdownLayout::default();
                                    atom.text_end + end + SUMMARY_CARD_END_MARKER.len()
                                }
                                None => limit,
                            };
                        }
                        None => {
                            atom.append(&widgets::text::raw_rows("[invalid summary card marker]"))
                        }
                    }
                }
                TranscriptMarkerKind::SummaryCardEnd => {
                    state.summary_card = None;
                    atom.summary_card = None;
                    atom.text_end = marker_start + SUMMARY_CARD_END_MARKER.len();
                }
                TranscriptMarkerKind::ThemeStyle => {
                    if marker_rest.starts_with(TRANSCRIPT_THEME_STYLE_END_MARKER) {
                        state.in_user_message_band = false;
                        state.carried_style = CarriedStyle::default();
                        atom.text_end = marker_start + TRANSCRIPT_THEME_STYLE_END_MARKER.len();
                    } else {
                        let marker_body =
                            &marker_rest[TRANSCRIPT_THEME_STYLE_MARKER_PREFIX.len()..];
                        let Some(marker_end) = marker_body.find(TOOL_DETAIL_MARKER_SUFFIX) else {
                            append_transcript_piece(
                                &mut atom,
                                marker_rest,
                                0,
                                marker_rest.len(),
                                state.in_markdown,
                                &mut state.markdown,
                                content_width,
                                state.thinking.current.is_some(),
                                false,
                            );
                            atom.text_end = limit;
                            push_transcript_atom(&mut blocks, &mut open, start, atom, state, key);
                            offset = limit;
                            continue;
                        };
                        atom.text_end = marker_start
                            + TRANSCRIPT_THEME_STYLE_MARKER_PREFIX.len()
                            + marker_end
                            + TOOL_DETAIL_MARKER_SUFFIX.len_utf8();
                        if let Some(styles) = marker_body[..marker_end].strip_prefix("start:")
                            && let Some((foreground, background)) = styles.split_once(':')
                        {
                            state.in_user_message_band =
                                background == USER_MESSAGE_BACKGROUND_TOKEN;
                            state.carried_style = CarriedStyle::of(
                                foreground,
                                (!background.is_empty()).then_some(background),
                            );
                        }
                    }
                }
            }
            let atom_end = atom.text_end;
            push_transcript_atom(&mut blocks, &mut open, start, atom, state, key);
            offset = atom_end;
        }

        // A run still open at the end of the text closes here. A notice at the very end leaves
        // the closer to the range that follows it, which the parse state reaches unchanged.
        if state.in_markdown && limit == text.len() && is_last {
            let start = transcript_block_start(&open, state);
            let mut atom = TranscriptAtom::new(limit, limit, TranscriptBlockKind::Markdown);
            atom.thinking_run = state.thinking.current;
            atom.summary_card = state.summary_card;
            append_markdown_closer(
                &mut atom,
                &state.markdown,
                state.accumulated_ends_with_newline,
            );
            if !atom.rows.is_empty() {
                push_transcript_atom(&mut blocks, &mut open, start, atom, state, key);
            }
        }

        match open.take() {
            Some(block) => blocks.push(block.finish(key, is_last)),
            None => {
                if is_last && let Some((last_block, last_mat)) = blocks.last_mut() {
                    let content = std::mem::take(&mut last_mat.content);
                    *last_mat = last_block.apply_wrapped(content, key.width, true);
                }
            }
        }
        blocks
    }
}

/// The rows a local notice paints: a blank row, its lines, and a blank row that separates it
/// from what follows, the frame every block between messages keeps.
///
/// The transcript parser draws a notice that arrives mid-response through this, and the panels
/// draw the ones that arrive between turns through it, so a notice looks the same either way.
pub(crate) fn notice_rows(foreground: &str, message: &str, width: usize) -> Vec<Line<'static>> {
    let message = sanitize_terminal_text(message);
    let styled = message
        .lines()
        .map(|line| {
            widgets::text::line(vec![widgets::text::span(
                theme::fg(foreground),
                line.to_owned(),
            )])
        })
        .collect::<Vec<_>>();
    let mut rows = vec![Line::default()];
    rows.extend(widgets::text::wrap_lines(&styled, width.max(1)));
    rows.push(Line::default());
    rows
}

fn transcript_block_start(
    open: &Option<OpenBlock>,
    state: &TranscriptParseState,
) -> Option<TranscriptBlockStart> {
    open.is_none().then(|| TranscriptBlockStart {
        markdown: Arc::new(state.markdown.clone()),
        in_markdown: state.in_markdown,
        in_user_message_band: state.in_user_message_band,
        carried_style: state.carried_style,
        thinking: state.thinking,
        summary_card: state.summary_card,
    })
}

fn push_transcript_atom(
    blocks: &mut Vec<(CachedBlock, MaterializedBlock)>,
    open: &mut Option<OpenBlock>,
    start: Option<TranscriptBlockStart>,
    mut atom: TranscriptAtom,
    state: &mut TranscriptParseState,
    key: &RenderKey,
) {
    if !atom.rows.is_empty() {
        state.accumulated_ends_with_newline = atom.ends_with_newline();
    }
    let carried_style = state.carried_style;
    fold_carried_style(&mut atom.rows, carried_style);
    // The band paints each row the marker covered; the blank row a trailing newline opens sits
    // past the band, the way the band's byte range ended on that newline.
    let mut band = vec![state.in_user_message_band; atom.rows.len()];
    if state.in_user_message_band
        && atom.ends_with_newline()
        && let Some(last) = band.last_mut()
    {
        *last = false;
    }
    let content = BlockRows {
        rows: atom.rows,
        mappings: atom.mappings,
        links: atom.links,
        band,
    };
    match open {
        None => {
            let start = start.expect("block start state is captured for a new block");
            *open = Some(OpenBlock {
                text_start: atom.text_start,
                text_end: atom.text_end,
                kind: atom.kind,
                content,
                tools: atom.tools,
                streaming_tool: atom.streaming_tool,
                live_bash_revision: atom.live_bash_revision,
                markdown_before: start.markdown,
                in_markdown_before: start.in_markdown,
                in_user_message_band_before: start.in_user_message_band,
                carried_style_before: start.carried_style,
                thinking_before: start.thinking,
                thinking_run: atom.thinking_run,
                summary_card_before: start.summary_card,
                summary_card: atom.summary_card,
            });
        }
        Some(block) => {
            let line_offset = block.content.rows.len().saturating_sub(1);
            block
                .tools
                .extend(atom.tools.into_iter().map(|tool| CachedToolDetail {
                    line_offset: tool.line_offset.saturating_add(line_offset),
                    ..tool
                }));
            block.content.append(content);
            block.text_end = atom.text_end;
            block.streaming_tool = block.streaming_tool.or(atom.streaming_tool);
            if atom.live_bash_revision != 0 {
                block.live_bash_revision = atom.live_bash_revision;
            }
            block.thinking_run = block.thinking_run.or(atom.thinking_run);
            block.summary_card = block.summary_card.or(atom.summary_card);
        }
    }
    if open.as_ref().is_some_and(|block| {
        block
            .content
            .rows
            .last()
            .is_some_and(widgets::text::is_blank_row)
    }) {
        let block = open.take().expect("open transcript block is present");
        blocks.push(block.finish(key, false));
    }
}

/// Applies the carried style under the styles `rows` already carry.
///
/// A span overrides the carried colour only with the colour its own sequence carried, which the
/// line producers wrote as `Indexed`/`Rgb`: a `Reset` colour emitted no sequence at all and so kept
/// the carried colour.
fn fold_carried_style(rows: &mut [Line<'static>], carried: CarriedStyle) {
    if carried.is_empty() {
        return;
    }
    for row in rows {
        let line_style = row.style;
        for span in &mut row.spans {
            let style = line_style.patch(span.style);
            span.style = Style {
                fg: match style.fg {
                    Some(Color::Indexed(_) | Color::Rgb(..)) => style.fg,
                    _ => carried.foreground.or(style.fg),
                },
                bg: match style.bg {
                    Some(Color::Indexed(_) | Color::Rgb(..)) => style.bg,
                    _ => carried.background.or(style.bg),
                },
                ..style
            };
        }
        row.style = Style::new();
    }
}

/// The characters of `rows`, one row per newline, without their styles.
#[cfg(test)] // The frozen cache oracle compares the rendered text.
pub(crate) fn block_text(rows: &[Line<'static>]) -> String {
    rows.iter()
        .map(|row| {
            row.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Reserves the band padding before laying out content such as Markdown lists and inline images.
fn transcript_content_width(width: usize, in_user_message_band: bool) -> usize {
    width.saturating_sub(usize::from(in_user_message_band))
}

/// Wraps one block's logical rows to `width`, painting the rows of the user message band.
///
/// The rows are wrapped once, when the block is built or rebuilt; a steady-state frame only reads
/// the cached lines. The blank row a trailing newline opens belongs to the block only when it is
/// the last one, so every block ends where the next one starts.
///
/// Returns the wrapped lines and, for each of them, whether it belongs to the band. The band flag
/// of a logical row covers every line the row wraps into, so a long user message keeps its margin
/// bar on all of its lines.
pub(crate) fn wrap_transcript_block_lines(
    content: &BlockRows,
    width: usize,
    is_last: bool,
) -> (
    Vec<CachedLine>,
    Vec<bool>,
    Vec<Option<WrappedMapping>>,
    Vec<vanora_tui_sdk::markdown::Link>,
) {
    let width = width.max(1);
    let band_width = u16::try_from(width).unwrap_or(u16::MAX);
    if content.rows.is_empty() {
        // An empty block still occupies the row its empty text painted.
        return (vec![CachedLine::Empty], vec![false], Vec::new(), Vec::new());
    }
    let mut lines = Vec::with_capacity(content.rows.len());
    let mut line_band = Vec::with_capacity(content.rows.len());
    let mut mappings = Vec::new();
    let mut wrapped_links = Vec::new();
    let has_mappings = !content.mappings.is_empty();
    let has_links = !content.links.is_empty();
    let mut logical_mappings = content.mappings.iter().enumerate().peekable();
    let mut link_cursor = 0usize;
    if has_mappings {
        mappings.reserve(content.rows.len());
    }
    for (index, row) in content.rows.iter().enumerate() {
        if !is_last && index + 1 == content.rows.len() && widgets::text::is_blank_row(row) {
            break;
        }
        let in_band = content.band.get(index).copied().unwrap_or(false);
        let room = transcript_content_width(width, in_band);
        let mapping = logical_mappings.next_if(|(_, (row, _))| *row == index);
        let row_links = if has_links {
            while link_cursor < content.links.len() && content.links[link_cursor].row < index {
                link_cursor += 1;
            }
            let start = link_cursor;
            while link_cursor < content.links.len() && content.links[link_cursor].row == index {
                link_cursor += 1;
            }
            &content.links[start..link_cursor]
        } else {
            &[]
        };
        widgets::text::wrap_line_with(row, room, mapping.is_some(), |wrapped, columns, join| {
            let visual_row = lines.len();
            if has_mappings {
                mappings.push(mapping.and_then(|(logical_mapping, (_, logical))| {
                    // A soft wrap can omit whitespace without painting any glyphs.
                    let has_join = join.is_some() || (columns.start == 0 && logical.join.is_some());
                    (!columns.is_empty() || has_join).then_some(WrappedMapping {
                        logical_mapping,
                        columns: columns.clone(),
                        padding: usize::from(in_band),
                        join,
                    })
                }));
            }
            for link in row_links {
                let start = link.columns.start.max(columns.start);
                let end = link.columns.end.min(columns.end);
                if start < end {
                    let pad = usize::from(in_band);
                    wrapped_links.push(vanora_tui_sdk::markdown::Link {
                        row: visual_row,
                        columns: (start - columns.start + pad)..(end - columns.start + pad),
                        url: link.url.clone(),
                    });
                }
            }
            let visual = if in_band {
                // A user message leaves a column between the bar and its text.
                // Include it in the band but omit it from a selection.
                let mut wrapped = wrapped.into_owned();
                wrapped.spans.insert(
                    0,
                    Span::styled(" ", widgets::text::decoration(Style::default())),
                );
                CachedLine::Owned(Box::new(widgets::text::user_message_band_row(
                    wrapped, band_width,
                )))
            } else {
                match wrapped {
                    std::borrow::Cow::Borrowed(_) => CachedLine::Logical(index),
                    std::borrow::Cow::Owned(mut wrapped) => {
                        wrapped.style.bg = row.style.bg;
                        CachedLine::Owned(Box::new(wrapped))
                    }
                }
            };
            lines.push(visual);
            line_band.push(in_band);
        });
    }
    (lines, line_band, mappings, wrapped_links)
}

/// Finds the next transcript marker in a single forward pass.
fn next_transcript_marker(text: &str) -> Option<(usize, TranscriptMarkerKind)> {
    let mut cursor = 0;
    while let Some(offset) = text[cursor..].find(TRANSCRIPT_MARKER_LEAD) {
        let position = cursor + offset;
        let rest = &text[position..];
        let kind = if rest.starts_with(TOOL_DETAIL_MARKER_PREFIX) {
            TranscriptMarkerKind::Tool
        } else if rest.starts_with(BASH_BLOCK_MARKER_PREFIX) {
            TranscriptMarkerKind::Bash
        } else if rest.starts_with(LIVE_BASH_MARKER) {
            TranscriptMarkerKind::LiveBash
        } else if rest.starts_with(TRANSCRIPT_IMAGE_MARKER_PREFIX) {
            TranscriptMarkerKind::Image
        } else if rest.starts_with(MARKDOWN_START_MARKER) {
            TranscriptMarkerKind::MarkdownStart
        } else if rest.starts_with(MARKDOWN_END_MARKER) {
            TranscriptMarkerKind::MarkdownEnd
        } else if rest.starts_with(TRANSCRIPT_THEME_STYLE_MARKER_PREFIX) {
            TranscriptMarkerKind::ThemeStyle
        } else if rest.starts_with(THINKING_START_MARKER) {
            TranscriptMarkerKind::ThinkingStart
        } else if rest.starts_with(THINKING_END_MARKER) {
            TranscriptMarkerKind::ThinkingEnd
        } else if rest.starts_with(SUMMARY_CARD_END_MARKER) {
            // The end marker shares the start prefix, so it is matched first.
            TranscriptMarkerKind::SummaryCardEnd
        } else if rest.starts_with(SUMMARY_CARD_START_MARKER_PREFIX) {
            TranscriptMarkerKind::SummaryCardStart
        } else {
            cursor = position + TRANSCRIPT_MARKER_LEAD.len_utf8();
            continue;
        };
        return Some((position, kind));
    }
    None
}

#[derive(Clone, Copy)]
pub(crate) enum TranscriptMarkerKind {
    Tool,
    Bash,
    LiveBash,
    Image,
    MarkdownStart,
    MarkdownEnd,
    ThemeStyle,
    ThinkingStart,
    ThinkingEnd,
    SummaryCardStart,
    SummaryCardEnd,
}

/// Appends one piece of a transcript segment to the atom being parsed and returns the offset just
/// past what it consumed.
///
/// A markdown segment renders its rows here; the surrounding theme-style markers carry the colours
/// the block adds to them. With `stop_at_cut` the piece ends at the markdown renderer's first cut
/// (see [`append_markdown_chunk`]): the rows it rendered do not depend on the text after it, so
/// the next piece continues the segment from the layout this one leaves behind and renders what
/// rendering the whole segment would. A raw piece splits at its first blank line, which its
/// line-per-row rendering also keeps identical. The block parser renders a whole markdown segment
/// through [`append_markdown_chunk`] instead, preparing the segment once for all of its chunks.
#[allow(clippy::too_many_arguments)] // Mirrors the parse state the piece reads.
fn append_transcript_piece(
    atom: &mut TranscriptAtom,
    text: &str,
    start: usize,
    limit: usize,
    markdown_enabled: bool,
    layout: &mut MarkdownLayout,
    width: usize,
    thinking: bool,
    stop_at_cut: bool,
) -> usize {
    let piece = &text[start..limit];
    if markdown_enabled {
        let normalized = vanora_tui_sdk::markdown::MarkdownText::new(piece);
        let presentation = widgets::markdown::sdk::MarkdownSource::new(&normalized, thinking);
        let source = presentation.prepare(layout);
        return append_markdown_chunk(
            atom,
            atom.text_start,
            atom.text_start + piece.len(),
            &source,
            0,
            layout,
            width,
            thinking,
            stop_at_cut,
            None,
        )
        .0;
    }
    let (content, cut) = if stop_at_cut {
        let cut = piece.find("\n\n").map(|blank| start + blank + 2);
        (
            widgets::text::raw_rows(&text[start..cut.unwrap_or(limit)]),
            cut,
        )
    } else {
        (widgets::text::raw_rows(piece), None)
    };
    let mut byte = atom.text_start;
    for (row, line) in text[start..cut.unwrap_or(limit)].split('\n').enumerate() {
        if !line.is_empty() && !line.chars().any(char::is_control) {
            atom.mappings.push((row, RowMapping::plain(line, byte)));
        }
        byte += line.len() + 1;
    }
    append_piece_rows(atom, content, thinking);
    cut.unwrap_or(limit)
}

/// Appends the rows of the markdown segment `source` holds, from its line `first_line` on, to
/// the atom being parsed. That line starts at byte `start` of `text`, and the segment ends at
/// `limit`.
///
/// Returns the offset just past what it consumed and how many lines that was: with `stop_at_cut`
/// the rows end at the renderer's first cut, after which the rows do not depend on the text that
/// follows, so the next chunk continues from the layout this one leaves behind.
#[allow(clippy::too_many_arguments)] // Mirrors the parse state the chunk reads.
fn append_markdown_chunk(
    atom: &mut TranscriptAtom,
    source_start: usize,
    limit: usize,
    source: &widgets::markdown::sdk::Prepared<'_>,
    first_line: usize,
    layout: &mut MarkdownLayout,
    width: usize,
    thinking: bool,
    stop_at_cut: bool,
    images: Option<(MarkdownImages<'_>, &str)>,
) -> (usize, usize) {
    let mut rows = source.render(first_line, layout, width, stop_at_cut);
    if let Some((images, source)) = images {
        images.expand(&mut rows, source, width);
    }
    let mut content = rows.lines;
    let link_row_offset = atom.rows.len();
    atom.links.extend(rows.links.into_iter().map(|mut link| {
        link.row += link_row_offset;
        link
    }));
    atom.mappings.extend(
        rows.mappings
            .into_iter()
            .enumerate()
            .filter_map(|(row, mut mapping)| {
                if mapping.columns.is_empty() && mapping.join.is_none() {
                    return None;
                }
                for span in &mut mapping.columns {
                    span.source.start += source_start;
                    span.source.end += source_start;
                }
                Some((row, mapping))
            }),
    );
    if rows.ends_with_newline {
        if content.is_empty() {
            content.push(Line::default());
        }
        content.push(Line::default());
    }
    let consumed = match rows.used_lines {
        Some(lines) => (
            source_start + source.byte_at_line(first_line + lines),
            lines,
        ),
        None => (limit, 0),
    };
    append_piece_rows(atom, content, thinking);
    consumed
}

/// Appends a piece's rows to the atom, in italics inside a thinking run.
fn append_piece_rows(atom: &mut TranscriptAtom, mut content: Vec<Line<'static>>, thinking: bool) {
    if thinking {
        let prose_color = theme::fg("text").fg;
        let thinking_color = theme::fg("thinkingText").fg;
        for row in &mut content {
            for span in &mut row.spans {
                if span.style.fg == prose_color {
                    span.style.fg = thinking_color;
                }
                span.style = span.style.add_modifier(Modifier::ITALIC);
            }
        }
    }
    if atom.rows.is_empty() {
        atom.rows = content;
    } else {
        atom.append(&content);
    }
}

/// Appends the closer of a fence the markdown segment left open to the atom being parsed.
pub(crate) fn append_markdown_closer(
    atom: &mut TranscriptAtom,
    layout: &MarkdownLayout,
    accumulated_ends_with_newline: bool,
) {
    let mut lines = Vec::new();
    widgets::markdown::close_layout(&mut lines, layout, accumulated_ends_with_newline);
    atom.append(&lines);
}
