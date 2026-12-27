//! The transcript render cache and its incremental refreshes.

use super::*;

fn ends_with_blank_row(block: &CachedBlock) -> bool {
    block.ends_with_blank_row
}

/// Whether the last transcript block before `index` (ignoring local notices, whose frame rows do
/// not alter the text stream's newline state) ended on a blank row.
fn accumulated_ends_with_newline_before(blocks: &[CachedBlock], index: usize) -> bool {
    blocks[..index]
        .iter()
        .rfind(|block| !block.is_notice())
        .is_some_and(ends_with_blank_row)
}

/// Whether every notice the layout was built with is still a block of its own.
///
/// A notice falls between the blocks the parser settled. One inside a block the layout kept
/// arrived after that block was laid out, so the text has to be parsed again.
fn notice_blocks_match(cache: &TranscriptLayout, key: &RenderKey) -> bool {
    key.notices.iter().eq(cache
        .blocks
        .iter()
        .filter(|block| block.is_notice())
        .map(|block| &block.text_start))
}

impl Transcript {
    /// Test-only mirror of `with_rendered` returning the concatenated rows, the focused tool's line
    /// and every tool's line; it takes the `RenderKey` inputs one by one.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render(
        &self,
        expanded_details: &HashSet<u64>,
        focused_detail: Option<u64>,
        width: usize,
        workspace_root: Option<&Path>,
        hide_thinking: bool,
        toggled_thinking: &HashSet<usize>,
        tool_details_key: &str,
    ) -> (String, Option<usize>, Vec<(u64, usize)>) {
        let toggled_summary_cards = HashSet::new();
        let request = TranscriptRenderRequest {
            expanded: expanded_details,
            all_tool_details_expanded: false,
            focused: focused_detail,
            width,
            workspace_root,
            hide_thinking,
            toggled_thinking,
            summary_cards_expanded: false,
            toggled_summary_cards: &toggled_summary_cards,
            tool_details_key,
        };
        let mut key = RenderKey::new(&request);
        key.notices = self.notice_offsets();
        self.refresh_render_cache(&key);
        let cache = self.layout.borrow();
        let cache = cache.as_ref().expect("render cache was refreshed");
        let mut line = 0usize;
        let mut rendered = String::with_capacity(self.text.len());
        let mut focused_detail_offset = None;
        let mut tool_detail_offsets = Vec::new();
        for (index, block) in cache.blocks.iter().enumerate() {
            for tool in &block.tools {
                let tool_line = line + tool.line_offset;
                tool_detail_offsets.push((tool.id, tool_line));
                if focused_detail == Some(tool.id) {
                    focused_detail_offset = Some(tool_line);
                }
            }
            let mat = self.materialize_block(cache, index);
            rendered.push_str(&block_text(&mat.content.rows));
            line += mat.content.rows.len().saturating_sub(1);
        }
        (rendered, focused_detail_offset, tool_detail_offsets)
    }

    /// Renders (or reuses) the block cache and hands the wrapped lines to `f`.
    ///
    /// `draw` keeps the transcript behind `&App`, so the cache lives behind a `RefCell`.
    pub(crate) fn with_rendered<R>(
        &self,
        request: &TranscriptRenderRequest<'_>,
        f: impl FnOnce(&RenderedTranscript<'_>) -> R,
    ) -> R {
        self.with_rendered_images(request, None, f)
    }

    pub(crate) fn with_rendered_images<R>(
        &self,
        request: &TranscriptRenderRequest<'_>,
        image_cell_size: Option<ImageCellSize>,
        f: impl FnOnce(&RenderedTranscript<'_>) -> R,
    ) -> R {
        let mut key = RenderKey::new(request);
        key.image_cell_size = image_cell_size;
        if self.image_previews_enabled && image_cell_size.is_some() && key.workspace_root.is_some()
        {
            key.markdown_image_width = Some(self.image_width_cells.clamp(1, 200) as u16);
        }
        key.notices = self.notice_offsets();
        key.viewports = self
            .card_viewports
            .iter()
            .map(|(id, offset)| (*id, *offset))
            .collect();
        key.focused_card = self.focused_card;
        self.refresh_render_cache(&key);
        let cache = self.layout.borrow();
        let cache = cache.as_ref().expect("render cache was refreshed");
        f(&RenderedTranscript {
            source_revision: self.source_revision(),
            transcript: self,
            cache,
            blocks: &cache.blocks,
            line_starts: &cache.line_starts,
            plain: &cache.plain,
            tool_detail_lines: &cache.tool_detail_lines,
            user_prompt_lines: &cache.user_prompt_lines,
            focused_line: cache.focused_line,
        })
    }

    /// Keeps a layout laid out at another width instead of laying the transcript out again at the
    /// width a frame asks for, while `hold` is set.
    ///
    /// A window being resized reports a new width for every frame, and each one would lay out
    /// every block again; the frame loop holds the layout while the size keeps changing and lets
    /// go once it settles, so the transcript is laid out at the size the resize ended on. Rows
    /// wider than the screen are clipped by the painter meanwhile.
    pub(crate) fn hold_layout_width(&self, hold: bool) {
        self.hold_layout_width.set(hold);
    }

    /// Brings the layout up to date with the text, the tool details and `requested`.
    ///
    /// A key that only expands, collapses or moves the focus between tool cards renders the blocks
    /// of those cards again, and one that only shows or collapses thinking runs or summary cards
    /// parses their stretch of the text again; any other setting lays the whole transcript out
    /// again. While [`Transcript::hold_layout_width`] is set, a layout at another width keeps its
    /// width.
    fn refresh_render_cache(&self, requested: &RenderKey) {
        let held_key = if self.hold_layout_width.get() {
            self.layout
                .borrow()
                .as_ref()
                .filter(|cache| cache.key.width != requested.width)
                .map(|cache| RenderKey {
                    width: cache.key.width,
                    ..requested.clone()
                })
        } else {
            None
        };
        let key = held_key.as_ref().unwrap_or(requested);
        let truncated_to = self.truncated_to.take();
        let mut slot = self.layout.borrow_mut();
        let cache = match slot.as_mut() {
            Some(cache) if cache.key == *key || cache.key.differs_only_in_toggles(key) => cache,
            _ => {
                self.rebuild_render_cache(&mut slot, key);
                return;
            }
        };
        let mut dirty_from = None;
        let mut reparse_tail = false;
        if let Some(len) = truncated_to {
            // The blocks the cut reached hold text that is gone; the tail refresh below parses
            // the text again from the first of them.
            cache.reopen_at(len);
        }
        if cache.key != *key {
            let previous = std::mem::replace(&mut cache.key, key.clone());
            dirty_from = self.refresh_render_cache_tool_cards(cache, &previous, key);
            match self.refresh_render_cache_regions(cache, &previous, key) {
                RegionRefresh::Spliced(None) => {}
                RegionRefresh::Spliced(Some(index)) => {
                    dirty_from =
                        Some(dirty_from.map_or(index, |current: usize| current.min(index)));
                }
                RegionRefresh::FromTail(index) => {
                    dirty_from =
                        Some(dirty_from.map_or(index, |current: usize| current.min(index)));
                    reparse_tail = true;
                }
                RegionRefresh::Rebuild => {
                    self.rebuild_render_cache(&mut slot, key);
                    return;
                }
            }
        }
        debug_assert!(cache.blocks.iter().all(|block| {
            block.hide_thinking == cache.key.hide_thinking
                && block.expanded
                    == block
                        .tools
                        .iter()
                        .any(|tool| cache.key.is_expanded(tool.id))
                && block.focused
                    == block
                        .tools
                        .iter()
                        .any(|tool| cache.key.focused == Some(tool.id))
                && match block.kind {
                    TranscriptBlockKind::Tool(detail_id) => {
                        block.tools.first().is_some_and(|tool| tool.id == detail_id)
                    }
                    TranscriptBlockKind::StreamingTool => block.tools.is_empty(),
                    TranscriptBlockKind::RawText
                    | TranscriptBlockKind::Markdown
                    | TranscriptBlockKind::Thinking
                    | TranscriptBlockKind::Bash
                    | TranscriptBlockKind::BashLive => true,
                }
        }));
        if reparse_tail
            || cache.text_revision != self.text_revision
            || cache.text_len != self.text.len()
        {
            let Some(index) = self.refresh_render_cache_tail(cache, key) else {
                self.rebuild_render_cache(&mut slot, key);
                return;
            };
            dirty_from = Some(dirty_from.map_or(index, |current: usize| current.min(index)));
        }
        if let Some(index) = self.refresh_render_cache_tool_details(cache, key) {
            dirty_from = Some(dirty_from.map_or(index, |current: usize| current.min(index)));
        }
        if let Some(index) = self.refresh_render_cache_streaming_tools(cache, key) {
            dirty_from = Some(dirty_from.map_or(index, |current: usize| current.min(index)));
        }
        if let Some(index) = self.refresh_render_cache_live_bash(cache, key) {
            dirty_from = Some(dirty_from.map_or(index, |current: usize| current.min(index)));
        }
        if !notice_blocks_match(cache, key) {
            // A notice fell inside a block the layout kept, which the parse could not have
            // placed; the whole text is laid out again.
            self.rebuild_render_cache(&mut slot, key);
            return;
        }
        if let Some(from) = dirty_from {
            cache.refresh_summaries_from(from);
        }
    }

    fn rebuild_render_cache(&self, slot: &mut Option<TranscriptLayout>, key: &RenderKey) {
        // A full parse only reads the transcript and its rendering inputs. Release the old
        // rows and source mappings first, so a resize does not keep two layouts alive.
        drop(slot.take());
        *slot = Some(self.build_render_cache(key));
    }

    pub(crate) fn build_render_cache(&self, key: &RenderKey) -> TranscriptLayout {
        let mut state = TranscriptParseState::default();
        let notices = self.sorted_notices();
        let parsed = self.parse_transcript_blocks_with_notices(
            &self.text,
            0,
            self.text.len(),
            &notices,
            &mut state,
            key,
            // A full build reads the whole text once; a later tail refresh splits the streamed
            // segment it re-parses.
            false,
            true,
        );
        let (blocks, materialized): (Vec<_>, Vec<_>) = parsed.into_iter().unzip();
        // Measuring every card during a full build transiently unpacks aged cold details; clear
        // that unpack cache so cold payloads stay compressed after the layout is built.
        self.cold_tool_cache.borrow_mut().clear();
        let mut row_cache = BlockRowCache::default();
        row_cache.seed_tail(0, materialized);
        let mut cache = TranscriptLayout {
            key: key.clone(),
            revision: 0,
            consumed: self.text.len(),
            markdown: Arc::default(),
            in_markdown: false,
            in_user_message_band: false,
            carried_style: CarriedStyle::default(),
            thinking: ThinkingParsePoint::default(),
            summary_card: None,
            blocks,
            row_cache: RefCell::new(row_cache),
            text_len: self.text.len(),
            text_revision: self.text_revision,
            line_starts: Vec::new(),
            tool_detail_lines: Vec::new(),
            user_prompt_lines: Vec::new(),
            thinking_hit_spans: Vec::new(),
            summary_card_hit_spans: Vec::new(),
            focused_line: None,
            plain: RefCell::default(),
        };
        cache.adopt_tail_state();
        cache.refresh_summaries();
        cache
    }

    /// Re-parses the open tail block (and anything appended after it), returning the index of the
    /// first block it rebuilt, or `None` if the whole layout needs rebuilding.
    fn refresh_render_cache_tail(
        &self,
        cache: &mut TranscriptLayout,
        key: &RenderKey,
    ) -> Option<usize> {
        let consumed = cache.consumed;
        // Blocks are in text order, so the ones the tail starts at are a suffix: dropping them
        // costs the tail, not a pass over every block on every streamed frame.
        let kept = cache
            .blocks
            .partition_point(|block| block.text_start < consumed);
        cache.blocks.truncate(kept);
        cache.row_cache.get_mut().invalidate_from(kept);
        let mut first_rebuilt = cache.blocks.len();
        let mut state = TranscriptParseState {
            markdown: (*cache.markdown).clone(),
            references_changed_at: None,
            in_markdown: cache.in_markdown,
            in_user_message_band: cache.in_user_message_band,
            carried_style: cache.carried_style,
            thinking: cache.thinking,
            summary_card: cache.summary_card,
            accumulated_ends_with_newline: accumulated_ends_with_newline_before(
                &cache.blocks,
                cache.blocks.len(),
            ),
        };
        let kept_notices = cache
            .blocks
            .iter()
            .filter(|block| block.is_notice())
            .count();
        let notices = self.sorted_notices();
        let tail = self.parse_transcript_blocks_with_notices(
            &self.text,
            consumed,
            self.text.len(),
            notices.get(kept_notices..).unwrap_or(&[]),
            &mut state,
            key,
            true,
            true,
        );
        if kept > 0
            && cache.in_markdown
            && (state.references_changed_at == Some(consumed)
                || (tail.is_empty() && cache.markdown.references_are_provisional()))
        {
            // Lookahead in a markdown segment can resolve a link before the
            // retained cut. Reopen the block containing its start marker,
            // which restores the reference environment before that segment.
            if let Some(start) = self
                .text
                .get(..consumed)
                .and_then(|text| text.rfind(MARKDOWN_START_MARKER))
            {
                let first = cache
                    .blocks
                    .partition_point(|block| block.text_end <= start);
                if first < kept && cache.blocks[first].text_start < consumed {
                    cache.blocks.truncate(first + 1);
                    cache.row_cache.get_mut().invalidate_from(first + 1);
                    cache.adopt_tail_state();
                    return self.refresh_render_cache_tail(cache, key);
                }
            }
            // An earlier segment boundary may have disappeared in a rewrite.
            return None;
        }
        let tail_was_empty = tail.is_empty();
        let (tail_blocks, tail_mats): (Vec<_>, Vec<_>) = tail.into_iter().unzip();
        cache.blocks.extend(tail_blocks);
        cache.row_cache.get_mut().seed_tail(kept, tail_mats);
        if tail_was_empty && let Some(last_index) = cache.blocks.len().checked_sub(1) {
            // Nothing follows the retained block now, so it owns the transcript's final line.
            self.rewrap_last_block(cache, last_index, key);
            // The retained block is the rebuilt one, so the line summaries must resume there.
            first_rebuilt = first_rebuilt.saturating_sub(1);
        }
        cache.text_len = self.text.len();
        cache.text_revision = self.text_revision;
        cache.adopt_tail_state();
        Some(first_rebuilt)
    }

    /// Re-renders the blocks whose tool details changed since they were cached, returning the index
    /// of the first block it rebuilt.
    fn refresh_render_cache_tool_details(
        &self,
        cache: &mut TranscriptLayout,
        key: &RenderKey,
    ) -> Option<usize> {
        let mut first_rebuilt = None;
        for index in 0..cache.blocks.len() {
            let stale = cache.blocks[index].tools.iter().any(|tool| {
                self.detail_revisions.get(&tool.id).copied().unwrap_or(0) != tool.revision
            });
            if !stale {
                continue;
            }
            self.rerender_cached_block(cache, index, key);
            first_rebuilt.get_or_insert(index);
        }
        first_rebuilt
    }

    /// Re-renders the blocks that hold a streamed tool call whose detail changed, or that the
    /// runtime has now taken over.
    fn refresh_render_cache_streaming_tools(
        &self,
        cache: &mut TranscriptLayout,
        key: &RenderKey,
    ) -> Option<usize> {
        let mut first_rebuilt = None;
        for index in 0..cache.blocks.len() {
            let Some((detail_id, revision)) = cache.blocks[index].streaming_tool else {
                continue;
            };
            let stale = self
                .tool_details
                .get(&detail_id)
                .is_none_or(|detail| !detail.streaming)
                || self.detail_revisions.get(&detail_id).copied().unwrap_or(0) != revision;
            if !stale {
                continue;
            }
            self.rerender_cached_block(cache, index, key);
            first_rebuilt.get_or_insert(index);
        }
        first_rebuilt
    }

    /// Re-renders the live `!` command block when its output, spinner or state changed.
    fn refresh_render_cache_live_bash(
        &self,
        cache: &mut TranscriptLayout,
        key: &RenderKey,
    ) -> Option<usize> {
        let mut first_rebuilt = None;
        for index in 0..cache.blocks.len() {
            if cache.blocks[index].live_bash_revision == 0
                || cache.blocks[index].live_bash_revision == self.live_bash_revision
            {
                continue;
            }
            self.rerender_cached_block(cache, index, key);
            first_rebuilt.get_or_insert(index);
        }
        first_rebuilt
    }

    /// Renders again the blocks of the tool cards `key` expands, collapses, or focuses differently
    /// from `previous`, the key the layout was built with. Returns the index of the first block it
    /// rebuilt.
    fn refresh_render_cache_tool_cards(
        &self,
        cache: &mut TranscriptLayout,
        previous: &RenderKey,
        key: &RenderKey,
    ) -> Option<usize> {
        debug_assert!(previous.differs_only_in_toggles(key));
        if previous.expanded == key.expanded
            && previous.focused == key.focused
            && previous.viewports == key.viewports
            && previous.focused_card == key.focused_card
        {
            return None;
        }
        let mut first_rebuilt = None;
        for index in 0..cache.blocks.len() {
            let changed = cache.blocks[index]
                .tools
                .iter()
                .any(|tool| previous.tool_card_changes(key, tool.id));
            if !changed {
                continue;
            }
            self.rerender_cached_block(cache, index, key);
            first_rebuilt.get_or_insert(index);
        }
        first_rebuilt
    }

    /// Parses again the stretches of text whose thinking runs or summary cards `key` shows or
    /// collapses differently from `previous`, the key the layout was built with.
    ///
    /// A collapsed run or card renders as one label and consumes its whole text, so toggling one
    /// changes which blocks its stretch becomes. A stretch runs from the block its start marker is
    /// in to the first block after it that starts outside it; when parsing the stretch again
    /// arrives at that block in the state the block started from, every block after it is
    /// unchanged and only the stretch is replaced. A stretch that reaches the open tail, or a
    /// parse that arrives in another state, leaves the rest of the text to the tail refresh.
    fn refresh_render_cache_regions(
        &self,
        cache: &mut TranscriptLayout,
        previous: &RenderKey,
        key: &RenderKey,
    ) -> RegionRefresh {
        if previous.hide_thinking != key.hide_thinking {
            for block in &mut cache.blocks {
                block.hide_thinking = key.hide_thinking;
            }
        }
        let blocks = &cache.blocks;
        let count = blocks.len();
        let mut regions: Vec<(usize, usize)> = Vec::new();

        if previous.hide_thinking != key.hide_thinking
            || previous.toggled_thinking != key.toggled_thinking
        {
            // The runs whose own toggle changed; a run the last block may still start has no
            // upper bound to scan up to.
            let flipped_runs =
                symmetric_difference(&previous.toggled_thinking, &key.toggled_thinking);
            let mut index = 0;
            while index < count {
                let runs_before = blocks[index].thinking_before.runs;
                let starts_changed_run = match blocks.get(index + 1) {
                    Some(next) => (runs_before..next.thinking_before.runs)
                        .any(|run| previous.thinking_run_changes(key, run)),
                    None => {
                        previous.hide_thinking != key.hide_thinking
                            || flipped_runs.iter().any(|run| *run >= runs_before)
                    }
                };
                if !starts_changed_run {
                    index += 1;
                    continue;
                }
                let mut end = index + 1;
                while end < count
                    && blocks[end]
                        .thinking_before
                        .current
                        .is_some_and(|run| previous.thinking_run_changes(key, run))
                {
                    end += 1;
                }
                regions.push((index, end));
                index = end;
            }
        }

        // `summary_cards_expanded` is the same under both keys, so a card changes exactly when
        // its own toggle does.
        let changed_cards =
            symmetric_difference(&previous.toggled_summary_cards, &key.toggled_summary_cards);
        for card in changed_cards {
            // The first block holding the card's rows is the one its start marker is in, unless
            // the parse was already inside the card there.
            let Some(first) = blocks
                .iter()
                .position(|block| block.summary_card == Some(card))
                .filter(|first| blocks[*first].summary_card_before != Some(card))
            else {
                return RegionRefresh::Rebuild;
            };
            let mut end = first + 1;
            while end < count && blocks[end].summary_card_before == Some(card) {
                end += 1;
            }
            regions.push((first, end));
        }

        regions.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (first, end) in regions {
            match merged.last_mut() {
                Some(last) if first < last.1 => last.1 = last.1.max(end),
                _ => merged.push((first, end)),
            }
        }
        // From the last stretch back, so splicing one leaves the indexes of those before it
        // alone; a stretch handed to the tail refresh drops every block after its start.
        let mut first_rebuilt = None;
        let mut tail_from = None;
        for &(first, end) in merged.iter().rev() {
            first_rebuilt = Some(first);
            if !self.splice_reparsed_region(cache, first, end, key) {
                cache.blocks.truncate(first + 1);
                cache.row_cache.get_mut().invalidate_from(first + 1);
                tail_from = Some(first);
            }
        }
        match tail_from {
            Some(first) => {
                cache.adopt_tail_state();
                // The stretches spliced after the fallback all sit before it.
                RegionRefresh::FromTail(first_rebuilt.unwrap_or(first))
            }
            None => RegionRefresh::Spliced(first_rebuilt),
        }
    }

    /// Parses blocks `first..end` again under `key`, and replaces them with the result once the
    /// parse arrives at the start of a cached block in the state that block started from. Returns
    /// whether it did.
    ///
    /// The new parse can close its blocks elsewhere than the old one did: a run that opens again
    /// ends with an end marker that starts a block of its own. Then the parse goes on to the next
    /// cached block, a few blocks at most, before it leaves the rest to the tail refresh.
    fn splice_reparsed_region(
        &self,
        cache: &mut TranscriptLayout,
        first: usize,
        mut end: usize,
        key: &RenderKey,
    ) -> bool {
        /// How many cached blocks past the stretch the parse may go to line up again.
        const MAX_EXTRA_BLOCKS: usize = 8;
        let state_before =
            |block: &CachedBlock, accumulated_ends_with_newline: bool| TranscriptParseState {
                markdown: (*block.markdown_before).clone(),
                references_changed_at: None,
                in_markdown: block.in_markdown_before,
                in_user_message_band: block.in_user_message_band_before,
                carried_style: block.carried_style_before,
                thinking: block.thinking_before,
                summary_card: block.summary_card_before,
                accumulated_ends_with_newline,
            };
        let starts_closed = accumulated_ends_with_newline_before(&cache.blocks, first);
        let mut start = cache.blocks[first].text_start;
        let mut state = state_before(&cache.blocks[first], starts_closed);
        let notices = self.sorted_notices();
        let mut notice_cursor = cache.blocks[..first]
            .iter()
            .filter(|block| block.is_notice())
            .count();
        let mut parsed: Vec<CachedBlock> = Vec::new();
        for _ in 0..=MAX_EXTRA_BLOCKS {
            let Some(next) = cache.blocks.get(end) else {
                return false;
            };
            let limit = next.text_start;
            // A block at the very end only holds the closer of a segment still open, which
            // belongs to the tail; a cached block before `end` that is still open continues
            // into it.
            if limit >= self.text.len() || !ends_with_blank_row(&cache.blocks[end - 1]) {
                return false;
            }
            let notices_until_end = cache.blocks[..end]
                .iter()
                .filter(|block| block.is_notice())
                .count();
            let region_notices = notices.get(notice_cursor..notices_until_end).unwrap_or(&[]);
            let blocks = self.parse_transcript_blocks_with_notices(
                &self.text,
                start,
                limit,
                region_notices,
                &mut state,
                key,
                true,
                false,
            );
            notice_cursor = notices_until_end;
            parsed.extend(blocks.into_iter().map(|(block, _)| block));
            let next = &cache.blocks[end];
            let closed = parsed.last().is_some_and(ends_with_blank_row);
            if closed
                && state.markdown == *next.markdown_before
                && state.in_markdown == next.in_markdown_before
                && state.in_user_message_band == next.in_user_message_band_before
                && state.carried_style == next.carried_style_before
                && state.thinking == next.thinking_before
                && state.summary_card == next.summary_card_before
            {
                let after = cache.blocks.split_off(end);
                cache.blocks.truncate(first);
                cache.blocks.extend(parsed);
                cache.blocks.extend(after);
                cache.row_cache.get_mut().clear();
                return true;
            }
            if !closed && let Some(open) = parsed.pop() {
                // The parse stopped inside a block, which is parsed again from its start
                // together with the next cached block.
                start = open.text_start;
                let open_starts_closed = parsed
                    .iter()
                    .rfind(|block| !block.is_notice())
                    .map_or(starts_closed, ends_with_blank_row);
                state = state_before(&open, open_starts_closed);
            } else {
                start = limit;
            }
            end += 1;
        }
        false
    }

    /// Re-wraps the final block with `is_last = true` after the blocks following it disappeared.
    fn rewrap_last_block(&self, cache: &mut TranscriptLayout, index: usize, key: &RenderKey) {
        if cache.blocks[index].is_notice() {
            if let Some(mat) = cache.blocks[index].notice_materialized(key.width, true) {
                let content = mat.content;
                let mat = cache.blocks[index].apply_wrapped(content, key.width, true);
                cache.row_cache.get_mut().put(index, Arc::new(mat));
            }
            return;
        }
        self.rerender_cached_block(cache, index, key);
    }

    /// Renders block `index` again from its own text range, with the parse state it started from.
    fn rerender_cached_block(&self, cache: &mut TranscriptLayout, index: usize, key: &RenderKey) {
        debug_assert!(!cache.blocks[index].is_notice());
        let accumulated_ends_with_newline =
            accumulated_ends_with_newline_before(&cache.blocks, index);
        let rendered =
            self.render_cached_block(&cache.blocks[index], key, accumulated_ends_with_newline);
        let is_last = index + 1 == cache.blocks.len();
        let block = &mut cache.blocks[index];
        block.kind = rendered.kind;
        block.streaming_tool = rendered.streaming_tool;
        block.live_bash_revision = rendered.live_bash_revision;
        block.expanded = rendered.tools.iter().any(|tool| key.is_expanded(tool.id));
        block.focused = rendered
            .tools
            .iter()
            .any(|tool| key.focused == Some(tool.id));
        block.tools = rendered.tools;
        let mat = block.apply_wrapped(rendered.content, key.width, is_last);
        cache.row_cache.get_mut().put(index, Arc::new(mat));
    }

    /// Returns the materialized rows for `cache.blocks[index]`, hitting `cache.row_cache` first
    /// and re-rendering the single block from `self.text` on a cache miss.
    pub(crate) fn materialize_block(
        &self,
        cache: &TranscriptLayout,
        index: usize,
    ) -> Arc<MaterializedBlock> {
        if let Some(mat) = cache.row_cache.borrow_mut().get(index) {
            return mat;
        }
        let is_last = index + 1 == cache.blocks.len();
        let block = &cache.blocks[index];
        let mat = if let Some(mat) = block.notice_materialized(cache.key.width, is_last) {
            mat
        } else {
            let accumulated_ends_with_newline =
                accumulated_ends_with_newline_before(&cache.blocks, index);
            let rendered =
                self.render_cached_block(block, &cache.key, accumulated_ends_with_newline);
            let (lines, line_band, mappings, links) =
                wrap_transcript_block_lines(&rendered.content, cache.key.width, is_last);
            MaterializedBlock {
                content: rendered.content,
                lines,
                mappings,
                links,
                line_band,
            }
        };
        let mat = Arc::new(mat);
        cache.row_cache.borrow_mut().put(index, Arc::clone(&mat));
        mat
    }

    /// One tool card as `key` shows it: expanded, collapsed, or scrolled in its viewport. A
    /// viewport keeps its whole wrapped body, for copying text selected inside it.
    pub(crate) fn tool_card(
        &self,
        detail_id: u64,
        detail: &ToolCallDetails,
        key: &RenderKey,
    ) -> widgets::tool_card::CardRows {
        let unpacked = if detail.is_cold() {
            let revision = self.detail_revisions.get(&detail_id).copied().unwrap_or(0);
            self.cold_tool_cache
                .borrow_mut()
                .get_or_unpack(detail_id, revision, detail)
        } else {
            None
        };
        let detail = unpacked.as_deref().unwrap_or(detail);
        let card = widgets::tool_card::render_card(
            detail,
            widgets::tool_card::CardView {
                show_details: key.is_expanded(detail_id),
                focused: key.focused == Some(detail_id),
                viewport: key.viewport_of(detail_id),
                viewport_focused: key.focused_card == Some(detail_id),
                image_cell_size: key.image_cell_size,
            },
            key.width,
            key.workspace_root.as_deref(),
            &key.tool_details_key,
        );
        if let Some(rows) = &card.viewport_rows {
            self.card_viewport_rows
                .borrow_mut()
                .insert(detail_id, Arc::clone(rows));
        }
        card
    }

    /// Re-renders a single block by replaying the parse over its own text range.
    fn render_cached_block(
        &self,
        block: &CachedBlock,
        key: &RenderKey,
        accumulated_ends_with_newline: bool,
    ) -> RenderedCachedBlock {
        let mut state = TranscriptParseState {
            markdown: (*block.markdown_before).clone(),
            references_changed_at: None,
            in_markdown: block.in_markdown_before,
            in_user_message_band: block.in_user_message_band_before,
            carried_style: block.carried_style_before,
            thinking: block.thinking_before,
            summary_card: block.summary_card_before,
            accumulated_ends_with_newline,
        };
        let blocks = self.parse_transcript_range(
            &self.text,
            block.text_start,
            block.text_end,
            &mut state,
            key,
            false,
            false,
        );
        let mut content = BlockRows::default();
        let mut tools = Vec::new();
        let mut kind = block.kind;
        let mut streaming_tool = None;
        let mut live_bash_revision = 0;
        for (index, (parsed, mat)) in blocks.into_iter().enumerate() {
            if index == 0 {
                kind = parsed.kind;
            }
            if parsed.streaming_tool.is_some() {
                streaming_tool = parsed.streaming_tool;
            }
            if parsed.live_bash_revision != 0 {
                live_bash_revision = parsed.live_bash_revision;
            }
            for tool in parsed.tools {
                tools.push(CachedToolDetail {
                    line_offset: tool.line_offset + content.rows.len().saturating_sub(1),
                    ..tool
                });
            }
            content.append(mat.content);
        }
        RenderedCachedBlock {
            content,
            tools,
            kind,
            streaming_tool,
            live_bash_revision,
        }
    }

    /// Drop every preview already recorded, so a settings change that disables images also
    /// clears the rows a resumed history brought in.
    pub(crate) fn clear_image_previews(&mut self) {
        let cleared_markdown = self.markdown_image_rasters.get_mut().clear();
        if !cleared_markdown
            && self.inline_previews.is_empty()
            && self.image_preview_count == 0
            && self
                .tool_details
                .values()
                .all(|detail| detail.image_previews.is_empty())
        {
            return;
        }
        let original_len = self.text.len();
        for index in 0..self.inline_previews.len() {
            let marker = transcript_image_marker(index);
            self.text = self.text.replace(&marker, "");
        }
        for notice in &mut self.stream_notices {
            notice.offset = notice.offset.min(self.text.len());
        }
        self.inline_previews.clear();
        self.image_rasters.clear();
        for detail in self.tool_details.values_mut() {
            detail.image_previews.clear();
        }
        self.image_preview_count = 0;
        if original_len != self.text.len() {
            self.note_text_rewrite(0..original_len, self.text.len());
        }
        // A card can paint the previews of its own result, and no detail revision reports their
        // removal, so the rendered rows are dropped instead of rebuilt from the cache.
        self.drop_render_cache();
    }

    /// Drops every cache of rendered rows, so the next frame reads the transcript again.
    pub(crate) fn drop_render_cache(&mut self) {
        self.layout.borrow_mut().take();
        self.cold_tool_cache.borrow_mut().clear();
    }
}

/// What parsing again the stretches of text a thinking or summary card toggle changed did to the
/// layout.
pub(crate) enum RegionRefresh {
    /// Every stretch was replaced in place; the first block rebuilt, if any was.
    Spliced(Option<usize>),
    /// A stretch could not be replaced on its own, so the blocks after its start were dropped for
    /// the tail refresh to parse again; the first block rebuilt.
    FromTail(usize),
    /// A toggled summary card is not where the blocks say a card starts, so the whole transcript
    /// is laid out again.
    Rebuild,
}

/// One cached block rendered again from its own text range.
struct RenderedCachedBlock {
    content: BlockRows,
    tools: Vec<CachedToolDetail>,
    kind: TranscriptBlockKind,
    streaming_tool: Option<(u64, u64)>,
    live_bash_revision: u64,
}

/// The items in exactly one of `first` and `second`.
fn symmetric_difference<T: Copy + PartialEq>(first: &[T], second: &[T]) -> Vec<T> {
    first
        .iter()
        .filter(|item| !second.contains(item))
        .chain(second.iter().filter(|item| !first.contains(item)))
        .copied()
        .collect()
}

/// Everything that changes how a block renders; a mismatch rebuilds the whole cache.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RenderKey {
    pub(crate) width: usize,
    pub(crate) image_cell_size: Option<ImageCellSize>,
    pub(crate) markdown_image_width: Option<u16>,
    pub(crate) hide_thinking: bool,
    /// Thinking runs whose visibility is flipped from `hide_thinking`, sorted.
    pub(crate) toggled_thinking: Vec<usize>,
    /// Whether summary cards start expanded; their own toggles flip that default.
    pub(crate) summary_cards_expanded: bool,
    /// Summary cards whose expansion is flipped from `summary_cards_expanded`, sorted by id.
    pub(crate) toggled_summary_cards: Vec<EntryId>,
    pub(crate) tool_details_key: String,
    pub(crate) workspace_root: Option<PathBuf>,
    pub(crate) expanded: Vec<u64>,
    pub(crate) all_tool_details_expanded: bool,
    pub(crate) focused: Option<u64>,
    /// The cards open in a viewport, with each one's first row, sorted by card.
    pub(crate) viewports: Vec<(u64, Option<usize>)>,
    /// The viewport card that has the focus.
    pub(crate) focused_card: Option<u64>,
    /// The palette the rows were painted in: cached spans hold resolved colours, so a theme
    /// preview, save, or reload has to lay the transcript out again.
    pub(crate) theme_generation: u64,
    /// The preferences the rows were rendered with, such as the code-block indent, the mermaid
    /// mode, and the output padding.
    pub(crate) preferences_generation: u64,
    /// The byte of the text each local notice follows, in the order the notices arrived. The
    /// rows of a notice are not part of the text, so a layout built before it arrived holds a
    /// different document.
    pub(crate) notices: Vec<usize>,
}

impl RenderKey {
    pub(crate) fn new(request: &TranscriptRenderRequest<'_>) -> Self {
        let mut expanded = request.expanded.iter().copied().collect::<Vec<_>>();
        expanded.sort_unstable();
        let mut toggled = request.toggled_thinking.iter().copied().collect::<Vec<_>>();
        toggled.sort_unstable();
        // `EntryId` has no ordering of its own; the ids sort by their text so the key stays stable
        // across the unordered set it was read from.
        let mut toggled_summary_cards = request
            .toggled_summary_cards
            .iter()
            .copied()
            .collect::<Vec<_>>();
        toggled_summary_cards.sort_by_key(EntryId::to_string);
        Self {
            width: request.width,
            image_cell_size: None,
            markdown_image_width: None,
            hide_thinking: request.hide_thinking,
            toggled_thinking: toggled,
            summary_cards_expanded: request.summary_cards_expanded,
            toggled_summary_cards,
            tool_details_key: request.tool_details_key.to_owned(),
            workspace_root: request.workspace_root.map(Path::to_path_buf),
            expanded,
            all_tool_details_expanded: request.all_tool_details_expanded,
            focused: request.focused,
            viewports: Vec::new(),
            focused_card: None,
            theme_generation: theme::generation(),
            preferences_generation: preferences::generation(),
            notices: Vec::new(),
        }
    }

    pub(crate) fn is_expanded(&self, detail_id: u64) -> bool {
        self.all_tool_details_expanded || self.expanded.binary_search(&detail_id).is_ok()
    }

    /// The first row of card `detail_id`'s viewport, when it has one open.
    pub(crate) fn viewport_of(&self, detail_id: u64) -> Option<Option<usize>> {
        self.viewports
            .binary_search_by_key(&detail_id, |(id, _)| *id)
            .ok()
            .map(|index| self.viewports[index].1)
    }

    /// Whether laying the transcript out with `other` only changes which tool cards are expanded or
    /// focused, and which thinking runs and summary cards show their content.
    ///
    /// Only a card's own rows read the first two, so the blocks of the cards that changed are the
    /// only ones to render again; a run or card that is shown or collapsed changes the blocks of
    /// its own stretch of the text, which can be found and parsed again on their own. Expanding
    /// every tool detail also repaints the `!` command blocks, which carry no card, so it lays the
    /// whole transcript out again.
    fn differs_only_in_toggles(&self, other: &Self) -> bool {
        // Destructured so a new field has to say whether it is a toggle.
        let Self {
            width,
            image_cell_size,
            markdown_image_width,
            hide_thinking: _,
            toggled_thinking: _,
            summary_cards_expanded,
            toggled_summary_cards: _,
            tool_details_key,
            workspace_root,
            expanded: _,
            all_tool_details_expanded,
            focused: _,
            viewports: _,
            focused_card: _,
            theme_generation,
            preferences_generation,
            notices,
        } = self;
        *width == other.width
            && *image_cell_size == other.image_cell_size
            && *markdown_image_width == other.markdown_image_width
            && *notices == other.notices
            && *summary_cards_expanded == other.summary_cards_expanded
            && *tool_details_key == other.tool_details_key
            && *workspace_root == other.workspace_root
            && *all_tool_details_expanded == other.all_tool_details_expanded
            && *theme_generation == other.theme_generation
            && *preferences_generation == other.preferences_generation
    }

    /// Whether thinking run `run` shows its content under one of the keys and not the other.
    fn thinking_run_changes(&self, other: &Self, run: usize) -> bool {
        self.shows_thinking_content(run) != other.shows_thinking_content(run)
    }

    /// Whether the card of `detail_id` renders differently under `other`.
    fn tool_card_changes(&self, other: &Self, detail_id: u64) -> bool {
        self.is_expanded(detail_id) != other.is_expanded(detail_id)
            || (self.focused == Some(detail_id)) != (other.focused == Some(detail_id))
            || self.viewport_of(detail_id) != other.viewport_of(detail_id)
            || (self.focused_card == Some(detail_id)) != (other.focused_card == Some(detail_id))
    }

    /// Whether thinking run `run` renders its content, `hide_thinking` flipped by its own toggle.
    pub(crate) fn shows_thinking_content(&self, run: usize) -> bool {
        !self.hide_thinking != self.toggled_thinking.binary_search(&run).is_ok()
    }

    /// Whether summary card `card` renders its content, `summary_cards_expanded` flipped by its
    /// own toggle.
    pub(crate) fn shows_summary_card_content(&self, card: EntryId) -> bool {
        self.summary_cards_expanded != self.toggled_summary_cards.contains(&card)
    }
}
