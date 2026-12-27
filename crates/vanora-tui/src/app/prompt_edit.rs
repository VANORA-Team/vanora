//! Prompt and interaction input editing.

use super::*;

impl App {
    pub(crate) fn reset_prompt_action(&mut self) {
        self.last_prompt_action = PromptAction::Other;
        self.prompt_yank_byte_range = None;
    }

    pub(crate) fn set_prompt(&mut self, prompt: String) {
        self.rename_prefill = false;
        self.cancel_prompt_autocomplete();
        self.prompt_pastes.clear();
        self.prompt_paste_counter = 0;
        self.prompt = normalize_prompt_newlines(prompt);
        self.cursor = self.prompt.graphemes(true).count();
        self.prompt_vertical_column = None;
        self.prompt_undo.clear();
        self.prompt_redo.clear();
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
        self.exit_prompt_history_browsing();
    }

    fn push_prompt_snapshot(
        stack: &mut Vec<PromptSnapshot>,
        prompt: &str,
        cursor: usize,
        prompt_pastes: &BTreeMap<u64, Arc<str>>,
        prompt_paste_counter: u64,
    ) {
        if stack.len() == MAX_PROMPT_UNDO_STEPS {
            stack.remove(0);
        }
        stack.push(PromptSnapshot {
            prompt: prompt.to_owned(),
            cursor,
            prompt_pastes: prompt_pastes.clone(),
            prompt_paste_counter,
        });
    }

    pub(crate) fn clear_prompt_text(&mut self) {
        self.cancel_prompt_autocomplete();
        self.prompt.clear();
        self.cursor = 0;
        self.prompt_pastes.clear();
        self.prompt_paste_counter = 0;
        self.prompt_jump = None;
        self.exit_prompt_history_browsing();
    }

    /// Pi clears the prompt editor on Ctrl+C. Text and pastes stay undoable;
    /// pending image attachments are part of the draft and are dropped too.
    pub(crate) fn clear_prompt_draft(&mut self) -> bool {
        self.rename_prefill = false;
        let had_text = !self.prompt.is_empty() || !self.prompt_pastes.is_empty();
        let had_draft = had_text || !self.pending_images.is_empty();
        if had_text {
            self.record_prompt_atomic_edit();
        }
        self.prompt_redo.clear();
        self.cancel_prompt_autocomplete();
        self.prompt.clear();
        self.cursor = 0;
        self.prompt_pastes.clear();
        self.prompt_paste_counter = 0;
        self.prompt_jump = None;
        self.prompt_vertical_column = None;
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
        self.exit_prompt_history_browsing();
        self.pending_images.clear();
        self.pending_image_source_bytes = 0;
        had_draft
    }

    pub(crate) fn expanded_prompt(&self) -> String {
        expand_prompt_pastes(&self.prompt, &self.prompt_pastes)
    }

    pub(crate) fn prompt_matches(&self, value: &str) -> bool {
        self.expanded_prompt().trim() == value.trim()
    }

    pub(crate) fn prompt_cursor_byte(&self) -> usize {
        self.prompt
            .grapheme_indices(true)
            .nth(self.cursor)
            .map_or(self.prompt.len(), |(byte, _)| byte)
    }

    pub(crate) fn prompt_cursor_at_byte(&self, byte: usize) -> usize {
        self.prompt[..byte].graphemes(true).count()
    }

    pub(crate) fn snap_prompt_cursor_to_paste_marker(&self, cursor: usize, direction: i8) -> usize {
        let cursor = cursor.min(self.prompt.graphemes(true).count());
        let byte = self
            .prompt
            .grapheme_indices(true)
            .nth(cursor)
            .map_or(self.prompt.len(), |(byte, _)| byte);
        for marker in prompt_paste_marker_spans(&self.prompt, &self.prompt_pastes) {
            if marker.byte_start < byte && byte < marker.byte_end {
                let nearer_start = byte - marker.byte_start <= marker.byte_end - byte;
                return self.prompt_cursor_at_byte(
                    if direction < 0 || (direction == 0 && nearer_start) {
                        marker.byte_start
                    } else {
                        marker.byte_end
                    },
                );
            }
        }
        cursor
    }

    pub(crate) fn record_prompt_atomic_edit(&mut self) {
        Self::push_prompt_snapshot(
            &mut self.prompt_undo,
            &self.prompt,
            self.cursor,
            &self.prompt_pastes,
            self.prompt_paste_counter,
        );
        self.prompt_redo.clear();
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
        self.prompt_vertical_column = None;
    }

    pub(crate) fn cancel_prompt_autocomplete(&mut self) {
        self.prompt_autocomplete_request_id =
            self.prompt_autocomplete_request_id.wrapping_add(1).max(1);
        if let Some(task) = self.prompt_autocomplete_task.take() {
            task.abort();
        }
        self.prompt_autocomplete_request = None;
        self.prompt_autocomplete_menu = None;
    }

    pub(crate) fn apply_prompt_autocomplete_results(
        &mut self,
        key: &PromptAutocompleteKey,
        items: Vec<PromptAutocompleteItem>,
        explicit_tab: bool,
    ) {
        if explicit_tab && let [item] = items.as_slice() {
            apply_prompt_autocomplete(self, key, item);
            self.cancel_prompt_autocomplete();
        } else {
            self.prompt_autocomplete_menu =
                (!items.is_empty()).then_some(PromptAutocompleteMenu { items, selected: 0 });
        }
    }

    fn record_prompt_character_edit(&mut self, ch: char) {
        if ch == '\n' || ch.is_whitespace() || !self.last_prompt_edit_was_word {
            Self::push_prompt_snapshot(
                &mut self.prompt_undo,
                &self.prompt,
                self.cursor,
                &self.prompt_pastes,
                self.prompt_paste_counter,
            );
        }
        self.prompt_redo.clear();
        self.last_prompt_edit_was_word = ch != '\n';
        self.reset_prompt_action();
        self.prompt_vertical_column = None;
    }

    pub(crate) fn undo_prompt(&mut self) {
        let Some(snapshot) = self.prompt_undo.pop() else {
            return;
        };
        self.exit_prompt_history_browsing();
        Self::push_prompt_snapshot(
            &mut self.prompt_redo,
            &self.prompt,
            self.cursor,
            &self.prompt_pastes,
            self.prompt_paste_counter,
        );
        self.prompt = snapshot.prompt;
        self.cursor = snapshot.cursor.min(self.prompt.graphemes(true).count());
        self.prompt_pastes = snapshot.prompt_pastes;
        self.prompt_paste_counter = snapshot.prompt_paste_counter;
        self.prompt_vertical_column = None;
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
    }

    pub(crate) fn redo_prompt(&mut self) {
        let Some(snapshot) = self.prompt_redo.pop() else {
            return;
        };
        self.exit_prompt_history_browsing();
        Self::push_prompt_snapshot(
            &mut self.prompt_undo,
            &self.prompt,
            self.cursor,
            &self.prompt_pastes,
            self.prompt_paste_counter,
        );
        self.prompt = snapshot.prompt;
        self.cursor = snapshot.cursor.min(self.prompt.graphemes(true).count());
        self.prompt_pastes = snapshot.prompt_pastes;
        self.prompt_paste_counter = snapshot.prompt_paste_counter;
        self.prompt_vertical_column = None;
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
    }

    pub(crate) fn reset_prompt_undo_after_submit(&mut self) {
        self.prompt_undo.clear();
        self.prompt_redo.clear();
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
        self.prompt_vertical_column = None;
    }

    pub(crate) fn add_prompt_history(&mut self, prompt: &str) {
        let prompt = prompt.trim();
        self.exit_prompt_history_browsing();
        if prompt.is_empty()
            || self
                .prompt_history
                .front()
                .is_some_and(|entry| entry == prompt)
        {
            return;
        }
        self.prompt_history.push_front(prompt.to_owned());
        self.prompt_history.truncate(100);
    }

    /// Appends user prompts from an older persisted history page to the older end of the editor
    /// history ring without duplicating prompts already present.
    pub(crate) fn add_older_prompt_history(&mut self, prompts: &[String]) {
        for prompt in prompts.iter().rev() {
            if self.prompt_history.len() >= 100 {
                break;
            }
            let prompt = prompt.trim();
            if prompt.is_empty() || self.prompt_history.iter().any(|entry| entry == prompt) {
                continue;
            }
            self.prompt_history.push_back(prompt.to_owned());
        }
    }

    pub(crate) fn navigate_prompt_history(&mut self, direction: i8) {
        self.prompt_vertical_column = None;
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
        self.prompt_redo.clear();
        if self.prompt_history.is_empty() {
            return;
        }

        let next_index = match (direction, self.prompt_history_index) {
            (-1, Some(index)) if index + 1 < self.prompt_history.len() => Some(index + 1),
            (-1, Some(_)) => return,
            (-1, None) => {
                self.record_prompt_atomic_edit();
                self.prompt_history_draft = Some(PromptHistoryDraft {
                    prompt: self.prompt.clone(),
                    cursor: self.cursor,
                    prompt_pastes: self.prompt_pastes.clone(),
                    prompt_paste_counter: self.prompt_paste_counter,
                });
                Some(0)
            }
            (1, Some(0)) => {
                self.prompt_history_index = None;
                if let Some(draft) = self.prompt_history_draft.take() {
                    self.prompt = draft.prompt;
                    self.cursor = draft.cursor.min(self.prompt.graphemes(true).count());
                    self.prompt_pastes = draft.prompt_pastes;
                    self.prompt_paste_counter = draft.prompt_paste_counter;
                } else {
                    self.clear_prompt_text();
                }
                self.prompt_vertical_column = None;
                return;
            }
            (1, Some(index)) => Some(index - 1),
            _ => return,
        };

        self.prompt_history_index = next_index;
        if let Some(index) = next_index
            && let Some(prompt) = self.prompt_history.get(index)
        {
            self.prompt.clone_from(prompt);
            self.prompt_pastes.clear();
            self.prompt_paste_counter = 0;
            self.cursor = if direction < 0 {
                0
            } else {
                self.prompt.graphemes(true).count()
            };
        }
        self.prompt_vertical_column = None;
    }

    pub(crate) fn exit_prompt_history_browsing(&mut self) {
        self.prompt_history_index = None;
        self.prompt_history_draft = None;
    }

    pub(crate) fn move_prompt_cursor_to_visual_row(
        &mut self,
        layout: &PromptLayout,
        direction: i8,
    ) {
        self.reset_prompt_action();
        let target_row = if direction < 0 {
            layout.cursor_row.saturating_sub(1)
        } else {
            layout.cursor_row + 1
        };
        let target_column = self.prompt_vertical_column.unwrap_or(layout.cursor_column);
        let target_cursor = layout
            .cursor_positions
            .iter()
            .enumerate()
            .filter_map(|(index, (row, column))| (*row == target_row).then_some((index, *column)))
            .min_by_key(|(_, column)| column.abs_diff(target_column))
            .map(|(index, _)| index);
        if let Some(index) = target_cursor {
            self.cursor = self.snap_prompt_cursor_to_paste_marker(index, direction);
            self.prompt_vertical_column = Some(target_column);
            self.last_prompt_edit_was_word = false;
            self.reset_prompt_action();
        }
    }

    /// Places the prompt cursor at the grapheme boundary nearest the clicked input cell.
    pub(crate) fn place_prompt_cursor(&mut self, hit: EditorInputHit, mouse: MouseEvent) {
        if !hit.contains(mouse) {
            return;
        }
        let layout = layout_prompt_input(&self.prompt, self.cursor, hit.width);
        let cursor = prompt_grapheme_at(&layout, hit, mouse);
        self.cursor = self.snap_prompt_cursor_to_paste_marker(cursor, 0);
        self.prompt_vertical_column = None;
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
        self.exit_prompt_history_browsing();
    }

    /// Places the prompt cursor at the clicked cell and starts a screen selection anchored there,
    /// so a drag extends it and a release without motion stays the plain click it was.
    pub(crate) fn begin_prompt_selection(&mut self, hit: EditorInputHit, mouse: MouseEvent) {
        self.place_prompt_cursor(hit, mouse);
        let anchor = self.cursor;
        self.prompt_selection = Some(PromptSelection {
            anchor,
            cursor: anchor,
            dragged: false,
        });
    }

    /// Extends the open prompt selection to the grapheme nearest the dragged input cell and reports
    /// whether the highlighted range changed.
    pub(crate) fn apply_prompt_selection_drag(
        &mut self,
        hit: EditorInputHit,
        mouse: MouseEvent,
    ) -> bool {
        if self.prompt_selection.is_none() {
            return false;
        }
        let layout = layout_prompt_input(&self.prompt, self.cursor, hit.width);
        let index = prompt_grapheme_at(&layout, hit, mouse);
        let selection = self
            .prompt_selection
            .as_mut()
            .expect("the prompt selection was checked above");
        let changed = !selection.dragged || selection.cursor != index;
        selection.cursor = index;
        selection.dragged = true;
        changed
    }

    /// Ends the prompt selection on a left release and returns the text copy-on-select copies.
    ///
    /// A release without a drag is the click that placed the cursor, so it drops the selection. A
    /// drag keeps its highlight after the copy, the way pi leaves a copied screen selection up, so
    /// Ctrl+X can copy it again when copy-on-select is off.
    pub(crate) fn apply_prompt_selection_release(&mut self) -> Option<String> {
        let selection = self.prompt_selection?;
        if !selection.dragged {
            self.prompt_selection = None;
            return None;
        }
        if !self.copy_on_select {
            return None;
        }
        self.selected_prompt_text()
            .filter(|text| !text.trim().is_empty())
    }

    /// The text between the prompt selection's ends, or `None` when they cover no grapheme.
    pub(crate) fn selected_prompt_text(&self) -> Option<String> {
        let selection = self.prompt_selection?;
        let graphemes = self.prompt.graphemes(true).collect::<Vec<_>>();
        let range = selection.range(&graphemes);
        (!range.is_empty()).then(|| graphemes[range].concat())
    }

    pub(crate) fn move_prompt_cursor_to_line_start(&mut self) {
        let graphemes = self.prompt.graphemes(true).collect::<Vec<_>>();
        let cursor = self.cursor.min(graphemes.len());
        self.cursor = graphemes[..cursor]
            .iter()
            .rposition(|grapheme| *grapheme == "\n")
            .map_or(0, |index| index + 1);
        self.prompt_vertical_column = None;
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
    }

    pub(crate) fn move_prompt_cursor_to_line_end(&mut self) {
        let graphemes = self.prompt.graphemes(true).collect::<Vec<_>>();
        let cursor = self.cursor.min(graphemes.len());
        self.cursor = graphemes[cursor..]
            .iter()
            .position(|grapheme| *grapheme == "\n")
            .map_or(graphemes.len(), |offset| cursor + offset);
        self.prompt_vertical_column = None;
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
    }

    pub(crate) fn move_prompt_cursor_word_left(&mut self) {
        let graphemes = self.prompt.graphemes(true).collect::<Vec<_>>();
        let cursor = self.cursor.min(graphemes.len());
        let target = prompt_word_cursor_left(&graphemes, cursor);
        self.cursor = self.snap_prompt_cursor_to_paste_marker(target, -1);
        self.prompt_vertical_column = None;
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
    }

    pub(crate) fn move_prompt_cursor_word_right(&mut self) {
        let graphemes = self.prompt.graphemes(true).collect::<Vec<_>>();
        let cursor = self.cursor.min(graphemes.len());
        let target = prompt_word_cursor_right(&graphemes, cursor);
        self.cursor = self.snap_prompt_cursor_to_paste_marker(target, 1);
        self.prompt_vertical_column = None;
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
    }

    pub(crate) fn move_prompt_cursor_left(&mut self) {
        let target = self.cursor.saturating_sub(1);
        self.cursor = self.snap_prompt_cursor_to_paste_marker(target, -1);
        self.prompt_vertical_column = None;
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
    }

    pub(crate) fn move_prompt_cursor_right(&mut self) {
        let target = (self.cursor + 1).min(self.prompt.graphemes(true).count());
        self.cursor = self.snap_prompt_cursor_to_paste_marker(target, 1);
        self.prompt_vertical_column = None;
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
    }

    pub(crate) fn jump_prompt_to_char(&mut self, target: &str, direction: PromptJumpDirection) {
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
        self.prompt_vertical_column = None;

        let graphemes = self.prompt.graphemes(true).collect::<Vec<_>>();
        let cursor = self.cursor.min(graphemes.len());
        let mut line_starts = vec![0];
        for (index, grapheme) in graphemes.iter().enumerate() {
            if *grapheme == "\n" {
                line_starts.push(index + 1);
            }
        }
        let current_line = line_starts
            .partition_point(|start| *start <= cursor)
            .saturating_sub(1);

        let mut found = None;
        match direction {
            PromptJumpDirection::Forward => {
                for line_index in current_line..line_starts.len() {
                    let start = line_starts[line_index];
                    let end = line_starts
                        .get(line_index + 1)
                        .map_or(graphemes.len(), |next_start| next_start - 1);
                    let search_start = if line_index == current_line {
                        cursor.saturating_add(1).max(start)
                    } else {
                        start
                    };
                    if let Some(index) =
                        (search_start.min(end)..end).find(|index| graphemes[*index] == target)
                    {
                        found = Some(index);
                        break;
                    }
                }
            }
            PromptJumpDirection::Backward => {
                for line_index in (0..=current_line).rev() {
                    let start = line_starts[line_index];
                    let end = line_starts
                        .get(line_index + 1)
                        .map_or(graphemes.len(), |next_start| next_start - 1);
                    let search_end = if line_index == current_line {
                        cursor.min(end)
                    } else {
                        end
                    };
                    if let Some(index) = (start..search_end)
                        .rev()
                        .find(|index| graphemes[*index] == target)
                    {
                        found = Some(index);
                        break;
                    }
                }
            }
        }

        if let Some(index) = found {
            let snap_direction = match direction {
                PromptJumpDirection::Forward => 1,
                PromptJumpDirection::Backward => -1,
            };
            self.cursor = self.snap_prompt_cursor_to_paste_marker(index, snap_direction);
        }
    }

    pub(crate) fn delete_prompt_word_before_cursor(&mut self) {
        self.exit_prompt_history_browsing();
        let graphemes = self.prompt.graphemes(true).collect::<Vec<_>>();
        let cursor = self.snap_prompt_cursor_to_paste_marker(self.cursor, -1);
        self.cursor = cursor;
        let start = prompt_word_cursor_left(&graphemes, cursor);
        self.kill_prompt_range(start, cursor, true);
    }

    pub(crate) fn delete_prompt_word_after_cursor(&mut self) {
        self.exit_prompt_history_browsing();
        let graphemes = self.prompt.graphemes(true).collect::<Vec<_>>();
        let cursor = self.snap_prompt_cursor_to_paste_marker(self.cursor, 1);
        self.cursor = cursor;
        let end = prompt_word_cursor_right(&graphemes, cursor);
        self.kill_prompt_range(cursor, end, false);
    }

    pub(crate) fn delete_prompt_to_line_start(&mut self) {
        self.exit_prompt_history_browsing();
        let graphemes = self.prompt.graphemes(true).collect::<Vec<_>>();
        let cursor = self.cursor.min(graphemes.len());
        let (line_start, _) = prompt_line_bounds(&graphemes, cursor);
        if cursor > line_start {
            self.kill_prompt_range(line_start, cursor, true);
        } else if cursor > 0 {
            self.kill_prompt_range(cursor - 1, cursor, true);
        }
    }

    pub(crate) fn delete_prompt_to_line_end(&mut self) {
        self.exit_prompt_history_browsing();
        let graphemes = self.prompt.graphemes(true).collect::<Vec<_>>();
        let cursor = self.cursor.min(graphemes.len());
        let (_, line_end) = prompt_line_bounds(&graphemes, cursor);
        if cursor < line_end {
            self.kill_prompt_range(cursor, line_end, false);
        } else if line_end < graphemes.len() {
            self.kill_prompt_range(cursor, cursor + 1, false);
        }
    }

    fn kill_prompt_range(&mut self, start: usize, end: usize, prepend: bool) {
        let graphemes = self.prompt.graphemes(true).collect::<Vec<_>>();
        let start = start.min(graphemes.len());
        let end = end.min(graphemes.len());
        if start >= end {
            return;
        }
        let mut byte_start = self
            .prompt
            .grapheme_indices(true)
            .nth(start)
            .map_or(self.prompt.len(), |(byte, _)| byte);
        let mut byte_end = self
            .prompt
            .grapheme_indices(true)
            .nth(end)
            .map_or(self.prompt.len(), |(byte, _)| byte);
        for marker in prompt_paste_marker_spans(&self.prompt, &self.prompt_pastes) {
            if marker.byte_start < byte_end && marker.byte_end > byte_start {
                byte_start = byte_start.min(marker.byte_start);
                byte_end = byte_end.max(marker.byte_end);
            }
        }
        if byte_start >= byte_end {
            return;
        }

        self.exit_prompt_history_browsing();
        let killed = expand_prompt_pastes(&self.prompt[byte_start..byte_end], &self.prompt_pastes);
        let accumulate = self.last_prompt_action == PromptAction::Kill;
        self.record_prompt_atomic_edit();
        self.prompt_kill_ring.kill(&killed, prepend, accumulate);
        let cursor = self.prompt[..byte_start].graphemes(true).count();
        self.prompt.replace_range(byte_start..byte_end, "");
        self.discard_unused_prompt_pastes();
        self.cursor = cursor;
        self.last_prompt_action = PromptAction::Kill;
    }

    pub(crate) fn discard_unused_prompt_pastes(&mut self) {
        if self.prompt_pastes.is_empty() {
            return;
        }
        let used = prompt_paste_marker_spans(&self.prompt, &self.prompt_pastes)
            .into_iter()
            .map(|marker| marker.id)
            .collect::<HashSet<_>>();
        self.prompt_pastes.retain(|id, _| used.contains(id));
    }

    pub(crate) fn yank_prompt_kill(&mut self) {
        let Some(killed) = self.prompt_kill_ring.newest().map(str::to_owned) else {
            return;
        };
        self.exit_prompt_history_browsing();
        self.record_prompt_atomic_edit();
        let byte = self
            .prompt
            .grapheme_indices(true)
            .nth(self.cursor)
            .map_or(self.prompt.len(), |(byte, _)| byte);
        let inserted = self.fold_prompt_paste(killed);
        let byte_end = byte + inserted.len();
        self.prompt.insert_str(byte, &inserted);
        self.cursor = self.prompt[..byte_end].graphemes(true).count();
        self.last_prompt_action = PromptAction::Yank;
        self.prompt_yank_byte_range = Some((byte, byte_end));
    }

    pub(crate) fn yank_pop_prompt_kill(&mut self) {
        if self.last_prompt_action != PromptAction::Yank || self.prompt_kill_ring.len() <= 1 {
            return;
        }
        let Some(previous) = self.prompt_kill_ring.newest().map(str::to_owned) else {
            return;
        };
        let Some((byte_start, byte_end)) = self.prompt_yank_byte_range else {
            return;
        };
        let Some(inserted) = self.prompt.get(byte_start..byte_end) else {
            return;
        };
        if expand_prompt_pastes(inserted, &self.prompt_pastes) != previous {
            return;
        }

        self.record_prompt_atomic_edit();
        self.prompt.replace_range(byte_start..byte_end, "");
        self.discard_unused_prompt_pastes();
        self.prompt_kill_ring.rotate();
        let Some(next) = self.prompt_kill_ring.newest().map(str::to_owned) else {
            return;
        };
        let inserted = self.fold_prompt_paste(next);
        self.prompt.insert_str(byte_start, &inserted);
        let byte_end = byte_start + inserted.len();
        self.cursor = self.prompt[..byte_end].graphemes(true).count();
        self.last_prompt_action = PromptAction::Yank;
        self.prompt_yank_byte_range = Some((byte_start, byte_end));
    }

    pub(crate) fn insert_char(&mut self, ch: char) {
        self.record_prompt_character_edit(ch);
        self.exit_prompt_history_browsing();
        let byte = self
            .prompt
            .grapheme_indices(true)
            .nth(self.cursor)
            .map(|(byte, _)| byte)
            .unwrap_or(self.prompt.len());
        self.prompt.insert(byte, ch);
        self.cursor = self.prompt[..byte + ch.len_utf8()].graphemes(true).count();
    }

    pub(crate) fn delete_before_cursor(&mut self) {
        self.exit_prompt_history_browsing();
        self.reset_prompt_action();
        if self.cursor == 0 {
            // Attachments sit before the text in the composer, so Backspace at
            // the start of the prompt removes the newest one.
            self.remove_last_pending_image();
            return;
        }
        let byte_cursor = self.prompt_cursor_byte();
        if let Some(marker) = prompt_paste_marker_spans(&self.prompt, &self.prompt_pastes)
            .into_iter()
            .find(|marker| marker.byte_start < byte_cursor && byte_cursor <= marker.byte_end)
        {
            self.delete_prompt_paste_marker_backward(marker);
            return;
        }
        let grapheme_starts = self
            .prompt
            .grapheme_indices(true)
            .map(|(byte, _)| byte)
            .collect::<Vec<_>>();
        let cursor = self.cursor.min(grapheme_starts.len());
        let Some(&start) = cursor
            .checked_sub(1)
            .and_then(|index| grapheme_starts.get(index))
        else {
            return;
        };
        self.record_prompt_atomic_edit();
        let end = grapheme_starts
            .get(cursor)
            .copied()
            .unwrap_or(self.prompt.len());
        self.prompt.replace_range(start..end, "");
        self.cursor = self.prompt[..start].graphemes(true).count();
    }

    /// Removes the newest pending image. The composer shows attachments before
    /// the text, so Backspace at the start of the prompt is the delete gesture.
    pub(crate) fn remove_last_pending_image(&mut self) -> bool {
        let Some(image) = self.pending_images.pop() else {
            return false;
        };
        self.pending_image_source_bytes = self
            .pending_image_source_bytes
            .saturating_sub(image.as_bytes().len());
        self.status = if self.pending_images.is_empty() {
            "Removed image".to_owned()
        } else {
            format!(
                "Removed image · {} image(s) ready for the next prompt",
                self.pending_images.len()
            )
        };
        true
    }

    pub(crate) fn delete_at_cursor(&mut self) {
        self.exit_prompt_history_browsing();
        self.reset_prompt_action();
        let byte_cursor = self.prompt_cursor_byte();
        if let Some(marker) = prompt_paste_marker_spans(&self.prompt, &self.prompt_pastes)
            .into_iter()
            .find(|marker| marker.byte_start <= byte_cursor && byte_cursor < marker.byte_end)
        {
            self.record_prompt_atomic_edit();
            self.prompt
                .replace_range(marker.byte_start..marker.byte_end, "");
            self.discard_unused_prompt_pastes();
            self.cursor = self.prompt_cursor_at_byte(marker.byte_start);
            return;
        }
        let grapheme_starts = self
            .prompt
            .grapheme_indices(true)
            .map(|(byte, _)| byte)
            .collect::<Vec<_>>();
        let Some(&start) = grapheme_starts.get(self.cursor) else {
            return;
        };
        self.record_prompt_atomic_edit();
        let end = grapheme_starts
            .get(self.cursor + 1)
            .copied()
            .unwrap_or(self.prompt.len());
        self.prompt.replace_range(start..end, "");
    }

    fn delete_prompt_paste_marker_backward(&mut self, marker: PromptPasteMarker) {
        self.record_prompt_atomic_edit();
        let prefix = self.prompt[..marker.byte_start].to_owned();
        let suffix = self.prompt[marker.byte_end..].to_owned();

        self.prompt_pastes.remove(&marker.id);
        let mut renumbered_pastes = BTreeMap::new();
        for (id, contents) in std::mem::take(&mut self.prompt_pastes) {
            let shifted_id = if id > marker.id { id - 1 } else { id };
            renumbered_pastes.insert(shifted_id, contents);
        }
        self.prompt_pastes = renumbered_pastes;
        self.prompt_paste_counter = self.prompt_paste_counter.saturating_sub(1);

        let prefix = renumber_prompt_paste_markers(&prefix, marker.id);
        let suffix = renumber_prompt_paste_markers(&suffix, marker.id);
        self.prompt = format!("{prefix}{suffix}");
        self.cursor = prefix.graphemes(true).count();
    }

    pub(crate) fn insert_interaction_char(&mut self, ch: char) {
        let byte = self
            .interaction_input
            .grapheme_indices(true)
            .nth(self.interaction_cursor)
            .map(|(byte, _)| byte)
            .unwrap_or(self.interaction_input.len());
        self.interaction_input.insert(byte, ch);
        self.interaction_cursor = self.interaction_input[..byte + ch.len_utf8()]
            .graphemes(true)
            .count();
        self.interaction_vertical_column = None;
    }

    pub(crate) fn move_interaction_cursor_to_visual_row(
        &mut self,
        layout: &PromptLayout,
        direction: i8,
    ) {
        let target_row = if direction < 0 {
            layout.cursor_row.saturating_sub(1)
        } else {
            layout.cursor_row + 1
        };
        let target_column = self
            .interaction_vertical_column
            .unwrap_or(layout.cursor_column);
        let target_cursor = layout
            .cursor_positions
            .iter()
            .enumerate()
            .filter_map(|(index, (row, column))| (*row == target_row).then_some((index, *column)))
            .min_by_key(|(_, column)| column.abs_diff(target_column))
            .map(|(index, _)| index);
        if let Some(index) = target_cursor {
            self.interaction_cursor = index;
            self.interaction_vertical_column = Some(target_column);
        }
    }

    pub(crate) fn move_interaction_cursor_to_line_boundary(&mut self, to_start: bool) {
        let graphemes = self.interaction_input.graphemes(true).collect::<Vec<_>>();
        let cursor = self.interaction_cursor.min(graphemes.len());
        self.interaction_cursor = if to_start {
            graphemes[..cursor]
                .iter()
                .rposition(|grapheme| *grapheme == "\n")
                .map_or(0, |index| index + 1)
        } else {
            graphemes[cursor..]
                .iter()
                .position(|grapheme| *grapheme == "\n")
                .map_or(graphemes.len(), |offset| cursor + offset)
        };
        self.interaction_vertical_column = None;
    }

    pub(crate) fn insert_prompt_paste(&mut self, raw_text: &str) {
        self.exit_prompt_history_browsing();
        self.record_prompt_atomic_edit();
        let mut pasted = normalize_bracketed_paste(raw_text);
        if pasted.is_empty() {
            return;
        }

        let byte = self
            .prompt
            .grapheme_indices(true)
            .nth(self.cursor)
            .map_or(self.prompt.len(), |(byte, _)| byte);
        let previous_char_is_word = self.prompt[..byte]
            .rsplit('\n')
            .next()
            .and_then(|line| line.chars().next_back())
            .is_some_and(is_ascii_word_character);
        if (pasted.starts_with('/') || pasted.starts_with('~') || pasted.starts_with('.'))
            && previous_char_is_word
        {
            pasted.insert(0, ' ');
        }

        let inserted = self.fold_prompt_paste(pasted);
        self.prompt.insert_str(byte, &inserted);
        self.cursor = self.prompt[..byte + inserted.len()].graphemes(true).count();
    }

    fn fold_prompt_paste(&mut self, pasted: String) -> String {
        let line_count = pasted.split('\n').count();
        let char_count = pasted.encode_utf16().count();
        // Preserve quoted markers verbatim even if their IDs are allocated by a later paste.
        if line_count > 10 || char_count > 1000 || pasted.contains("[paste #") {
            let id = self.prompt_paste_counter.saturating_add(1);
            self.prompt_paste_counter = id;
            self.prompt_pastes.insert(id, Arc::from(pasted));
            if line_count > 10 {
                format!("[paste #{id} +{line_count} lines]")
            } else {
                format!("[paste #{id} {char_count} chars]")
            }
        } else {
            pasted
        }
    }

    pub(crate) fn delete_interaction_before_cursor(&mut self) {
        if self.interaction_cursor == 0 {
            return;
        }
        let graphemes = self
            .interaction_input
            .grapheme_indices(true)
            .collect::<Vec<_>>();
        let cursor = self.interaction_cursor.min(graphemes.len());
        let Some(&(start, _)) = cursor.checked_sub(1).and_then(|index| graphemes.get(index)) else {
            return;
        };
        let end = graphemes
            .get(cursor)
            .map_or(self.interaction_input.len(), |(byte, _)| *byte);
        self.interaction_input.replace_range(start..end, "");
        self.interaction_cursor = self.interaction_input[..start].graphemes(true).count();
        self.interaction_vertical_column = None;
    }

    pub(crate) fn delete_interaction_at_cursor(&mut self) {
        let start = self
            .interaction_input
            .grapheme_indices(true)
            .nth(self.interaction_cursor)
            .map(|(i, _)| i);
        let end = self
            .interaction_input
            .grapheme_indices(true)
            .nth(self.interaction_cursor + 1)
            .map(|(i, _)| i)
            .unwrap_or(self.interaction_input.len());
        if let Some(start) = start {
            self.interaction_input.replace_range(start..end, "");
            self.interaction_vertical_column = None;
        }
    }
}
