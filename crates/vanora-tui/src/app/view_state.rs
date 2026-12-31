//! Interaction replies, tool detail focus, transcript scrolling and flash messages.

use super::*;

pub(crate) const LIVE_TRIM_TEXT_BYTES: usize = 512 * 1024;
pub(crate) const LIVE_TRIM_TOOL_DETAILS: usize = 256;

impl App {
    pub(crate) fn reset_interaction_input(&mut self) {
        self.interaction_input.clear();
        self.interaction_cursor = 0;
        self.interaction_vertical_column = None;
        self.interaction_choice = 0;
        self.ask_form = AskForm::default();
    }

    pub(crate) fn current_interaction(&self) -> Option<&UiInteractionRequest> {
        self.pending_interactions.front()
    }

    fn tool_detail_ids(&self) -> Vec<u64> {
        self.transcript.tool_detail_ids_in_order().to_vec()
    }

    pub(crate) fn focused_tool_detail_id(&self) -> Option<u64> {
        self.tool_detail_focus
            .and_then(|index| self.tool_detail_ids().get(index).copied())
    }

    fn tool_detail_shows_image_inline(&self, id: u64) -> bool {
        self.transcript
            .tool_details
            .get(&id)
            .is_some_and(ToolCallDetails::shows_image_inline)
    }

    /// The anchor that keeps card `id` on the window row the last frame painted its top border
    /// on, when that border was on screen.
    fn card_anchor_for(&self, id: u64) -> Option<(u64, usize)> {
        self.last_tool_cards
            .iter()
            .find(|hit| hit.id == id)
            .and_then(|hit| hit.title_offset)
            .map(|offset| (id, offset))
    }

    /// Flips every tool card and summary card at once; F4 still browses and flips one tool card
    /// at a time. The first card whose top border is on screen stays on its row, so the reader
    /// keeps their place while the cards around it grow or shrink.
    pub(crate) fn toggle_all_tool_details(&mut self) {
        self.card_anchor = self
            .last_tool_cards
            .iter()
            .find_map(|hit| hit.title_offset.map(|offset| (hit.id, offset)));
        self.all_tool_details_expanded = !self.all_tool_details_expanded;
        self.expanded_tool_details.clear();
        self.summary_cards_expanded = self.all_tool_details_expanded;
        self.toggled_summary_cards.clear();
        let key = self.keymap.current().display_keys(keymap::TOOLS_EXPAND);
        self.status = if self.all_tool_details_expanded {
            format!("Tool output: expanded · {key} to collapse · F4 browse calls")
        } else {
            format!("Tool output: collapsed · {key} to expand · F4 browse calls")
        };
    }

    pub(crate) fn focus_tool_details(&mut self) {
        let len = self.tool_detail_ids().len();
        if len == 0 {
            self.status = if self.transcript.streaming_tool_calls.is_empty() {
                "No tool calls to browse".to_owned()
            } else if self
                .transcript
                .streaming_tool_calls
                .values()
                .any(|call| !call.complete)
            {
                "The model is still writing a tool call · its card shows once the call is complete"
                    .to_owned()
            } else {
                format!(
                    "Tool call is still streaming · {} toggles its preview",
                    self.keymap.current().display_keys(keymap::TOOLS_EXPAND)
                )
            };
            return;
        }
        self.tool_detail_focus = Some(len - 1);
        self.reveal_focused_tool_detail = true;
        self.follow_output();
        self.status =
            "Tool call focus · ↑/↓ or j/k move · Enter show/hide · ←/→ hide/show · PgUp/PgDn scroll · Esc return".to_owned();
    }

    pub(crate) fn move_tool_detail_focus(&mut self, direction: isize) {
        let len = self.tool_detail_ids().len();
        if len == 0 {
            self.tool_detail_focus = None;
            self.reveal_focused_tool_detail = false;
            return;
        }
        let index = self.tool_detail_focus.unwrap_or(len - 1);
        let next = if direction < 0 {
            index.saturating_sub(direction.unsigned_abs())
        } else {
            index.saturating_add(direction as usize).min(len - 1)
        };
        self.tool_detail_focus = Some(next);
        self.reveal_focused_tool_detail = true;
        self.follow_output();
        self.status = format!(
            "Tool call {}/{} · Enter show/hide · ←/→ hide/show · PgUp/PgDn scroll · Esc return",
            next + 1,
            len
        );
    }

    pub(crate) fn toggle_focused_tool_detail(&mut self) {
        let Some(id) = self.focused_tool_detail_id() else {
            return;
        };
        if self.tool_detail_shows_image_inline(id) {
            return;
        }
        if !self.expanded_tool_details.remove(&id) {
            self.expanded_tool_details.insert(id);
        }
        self.keep_card_in_place_or_reveal(id);
        self.status =
            "Tool call focus · ↑/↓ or j/k move · Enter show/hide · ←/→ hide/show · PgUp/PgDn scroll · Esc return".to_owned();
    }

    /// After card `id` changed size: keeps it on its window row when it was on screen, and
    /// otherwise reveals it, the way moving the F4 focus onto it does.
    fn keep_card_in_place_or_reveal(&mut self, id: u64) {
        match self.card_anchor_for(id) {
            Some(anchor) => self.card_anchor = Some(anchor),
            None => {
                self.reveal_focused_tool_detail = true;
                self.follow_output();
            }
        }
    }

    /// Opens collapsed card `id` into a scrollable viewport, when it is not open already, and
    /// gives it the focus the wheel and Esc act on. The viewport stays open, at its scroll
    /// position, after the focus moves on.
    pub(crate) fn focus_card_viewport(&mut self, id: u64) -> bool {
        let opened = !self.transcript.card_viewports.contains_key(&id);
        self.transcript.card_viewports.entry(id).or_insert(None);
        let focused = self.transcript.focused_card.replace(id) != Some(id);
        if focused {
            self.status =
                "Card focused · wheel scrolls inside it · Esc or a click outside leaves".to_owned();
        }
        opened || focused
    }

    /// Takes the focus from the focused card; its viewport stays open where it was scrolled.
    /// `false` when no card had the focus.
    pub(crate) fn blur_card(&mut self) -> bool {
        self.transcript.focused_card.take().is_some()
    }

    /// Where the last frame painted card `id`'s viewport, when it painted one.
    pub(crate) fn card_viewport_hit(&self, id: u64) -> Option<CardViewportHit> {
        self.last_tool_cards
            .iter()
            .find(|hit| hit.id == id)
            .and_then(|hit| hit.viewport)
    }

    /// Moves card `id`'s viewport to show body row `start` first; `false` when it was there.
    pub(crate) fn set_card_viewport_start(&mut self, id: u64, start: usize) -> bool {
        let Some(viewport) = self.card_viewport_hit(id) else {
            return false;
        };
        let start = start.min(viewport.geometry.max);
        let previous = self
            .transcript
            .card_viewports
            .insert(id, Some(start))
            .flatten()
            .unwrap_or(viewport.geometry.start);
        previous != start
    }

    /// Scrolls card `id`'s viewport by `rows` body rows, up when negative; `false` when it could
    /// not move.
    pub(crate) fn scroll_card_viewport_by(&mut self, id: u64, rows: isize) -> bool {
        let Some(current) = self.card_viewport_start(id) else {
            return false;
        };
        self.set_card_viewport_start(id, current.saturating_add_signed(rows))
    }

    /// The first body row card `id`'s viewport shows or was just asked to show. Several mouse
    /// events can arrive before the next frame lays the card out again, so they add up from the
    /// position already asked for rather than the one last painted.
    pub(crate) fn card_viewport_start(&self, id: u64) -> Option<usize> {
        let viewport = self.card_viewport_hit(id)?;
        Some(
            self.transcript
                .card_viewports
                .get(&id)
                .copied()
                .flatten()
                .unwrap_or(viewport.geometry.start)
                .min(viewport.geometry.max),
        )
    }

    /// Scrolls the focused card's viewport by one wheel notch; `false` when it could not move.
    pub(crate) fn scroll_card_viewport(&mut self, direction: i8) -> bool {
        let Some(id) = self.transcript.focused_card else {
            return false;
        };
        let lines = self.wheel_scroll_lines.unwrap_or(3).max(1) as isize;
        self.scroll_card_viewport_by(id, if direction < 0 { -lines } else { lines })
    }

    /// The plan quota window the band shows: the one the reader clicked through to, else the one
    /// that runs out first.
    pub(crate) fn displayed_plan_quota_window(
        &self,
    ) -> Option<&vanora_core::runtime::PlanQuotaWindow> {
        let quota = self.plan_quota.as_ref()?;
        self.plan_quota_window
            .and_then(|index| quota.windows.get(index))
            .or_else(|| quota.tightest())
    }

    /// Shows the next window of the plan's quota on the band, after a click on it; from the last
    /// window it wraps to the first.
    pub(crate) fn cycle_plan_quota_window(&mut self) {
        let Some(quota) = self.plan_quota.as_ref() else {
            return;
        };
        let count = quota.windows.len();
        if count < 2 {
            self.status = "The plan reports one quota window".to_owned();
            return;
        }
        let shown = self
            .plan_quota_window
            .filter(|index| *index < count)
            .or_else(|| {
                let tightest = quota.tightest()?;
                quota.windows.iter().position(|window| window == tightest)
            })
            .unwrap_or(0);
        let next = (shown + 1) % count;
        self.plan_quota_window = Some(next);
        self.status = format!(
            "Plan quota: the {} window · click it for the next one",
            quota.windows[next].label()
        );
    }

    /// Folds the pinned plan to its one-row rule, or shows its steps again.
    pub(crate) fn toggle_pinned_plan(&mut self) {
        self.plan_collapsed = !self.plan_collapsed;
        let key = self.keymap.current().display_keys(keymap::PROGRESS_TOGGLE);
        self.status = if self.todo_state.items().is_empty() {
            format!(
                "No plan yet · the agent's TODO steps pin above the status band · {key} folds them"
            )
        } else if self.plan_collapsed {
            format!("Plan folded to one row · {key} shows the steps")
        } else {
            format!("Plan steps shown · {key} folds them")
        };
    }

    /// The text selected inside a card's viewport: its rows of the card body, each cut to the
    /// selected columns, the frame and soft wraps handled the way a transcript copy handles them.
    pub(crate) fn selected_card_text(&self) -> Option<String> {
        let selection = self.card_selection?;
        let viewport = self.card_viewport_hit(selection.id)?;
        let rows = self
            .transcript
            .card_viewport_rows
            .borrow()
            .get(&selection.id)
            .cloned()?;
        let ((first, _), (last, _)) = selection.ordered();
        let texts = (first..=last.min(rows.len().saturating_sub(1)))
            .map(|row| {
                let text = widgets::text::copy_row_text(&rows[row]);
                let slice = selection
                    .columns(row, viewport.text_width)
                    .map(|(start, end)| slice_display_columns(&text, start, end))
                    .unwrap_or_default();
                (text, slice)
            })
            .collect::<Vec<_>>();
        let copied = widgets::text::copied_text(
            texts
                .iter()
                .map(|(text, slice)| (text.as_str(), slice.clone())),
        );
        (!copied.trim().is_empty()).then_some(copied)
    }

    /// Expands or collapses card `id` from a click on its top border.
    ///
    /// A click leaves the keyboard alone: it does not enter the F4 tool browsing mode, which owns
    /// every key until Esc, so the reader can keep typing after toggling a card. The card stays on
    /// the row it was clicked on and grows or shrinks below it.
    pub(crate) fn toggle_tool_detail_by_id(&mut self, id: u64) {
        if self.tool_detail_shows_image_inline(id) || !self.tool_detail_ids().contains(&id) {
            return;
        }
        self.card_anchor = self.card_anchor_for(id);
        // An expanded card shows everything, so it needs no viewport of its own; collapsing it
        // again returns the plain collapsed card.
        if self.transcript.card_viewports.remove(&id).is_some() {
            self.transcript.card_viewport_rows.borrow_mut().remove(&id);
            if self.transcript.focused_card == Some(id) {
                self.transcript.focused_card = None;
            }
            if self
                .card_selection
                .is_some_and(|selection| selection.id == id)
            {
                self.card_selection = None;
            }
        }
        if !self.expanded_tool_details.remove(&id) {
            self.expanded_tool_details.insert(id);
            self.status = "Tool details shown · Click the card's title to hide".to_owned();
        } else {
            self.status = "Tool details hidden · Click the card's title to show".to_owned();
        }
    }

    /// Flips one thinking run against the global `show_thinking_blocks` default.
    pub(crate) fn toggle_thinking_run(&mut self, run: usize) {
        let flipped = !self.toggled_thinking_runs.remove(&run);
        if flipped {
            self.toggled_thinking_runs.insert(run);
        }
        self.status = if flipped != self.show_thinking_blocks {
            "Thinking shown · Click to hide".to_owned()
        } else {
            "Thinking hidden · Click to show".to_owned()
        };
    }

    /// Scrolls the visible transcript panel by one wheel event. `fast` is alt+wheel's five-times
    /// multiplier. The wheel never drops a live text selection.
    pub(crate) fn scroll_with_wheel(&mut self, direction: i8, fast: bool) {
        // The wheel scrolls the page the frame shows in place of the transcript, in the order the
        // frame picks it: an agent's or a team session's page first, then the panels.
        let target = if self.agent_view.is_some() {
            TranscriptScroll::Preview
        } else if self.show_todos {
            TranscriptScroll::Todos
        } else if self.show_info_page {
            TranscriptScroll::InfoPage
        } else if self.show_team {
            TranscriptScroll::Team
        } else {
            TranscriptScroll::Transcript
        };
        let lines = match self.wheel_scroll_lines {
            Some(lines) => lines.max(1),
            None => self.wheel_accelerator.next(direction, Instant::now()),
        };
        let lines = lines.saturating_mul(if fast { 5 } else { 1 });
        let offset = target.offset(self);
        let next = if direction < 0 {
            offset.saturating_add(lines)
        } else {
            offset.saturating_sub(lines)
        };
        target.set_offset(self, next);
    }

    /// Moves within the last painted transcript and updates whether new output is followed.
    pub(crate) fn set_transcript_scroll(&mut self, offset: usize) {
        let max_offset = self
            .document_rows
            .saturating_sub(self.transcript_rows.max(1));
        let offset = offset.min(max_offset);
        if offset == 0 {
            self.follow_output();
        } else if offset != self.scroll_from_bottom {
            self.scroll_from_bottom = offset;
            self.freeze_transcript_scroll();
        }
    }

    /// Flips one summary card against the global `summary_cards_expanded` default.
    pub(crate) fn toggle_summary_card(&mut self, card: EntryId) {
        if !self.toggled_summary_cards.remove(&card) {
            self.toggled_summary_cards.insert(card);
        }
    }

    pub(crate) fn set_focused_tool_detail_expanded(&mut self, expanded: bool) {
        let Some(id) = self.focused_tool_detail_id() else {
            return;
        };
        if self.tool_detail_shows_image_inline(id) {
            return;
        }
        if expanded {
            self.expanded_tool_details.insert(id);
        } else {
            self.expanded_tool_details.remove(&id);
        }
        self.keep_card_in_place_or_reveal(id);
        self.status =
            "Tool call focus · ↑/↓ or j/k move · Enter show/hide · ←/→ hide/show · PgUp/PgDn scroll · Esc return".to_owned();
    }

    pub(crate) fn exit_tool_detail_focus(&mut self) {
        self.tool_detail_focus = None;
        self.reveal_focused_tool_detail = false;
        self.status = "Tool call focus closed · F4 to browse calls".to_owned();
    }

    pub(crate) fn update_interaction_status(&mut self) {
        self.state = RunState::AwaitingInteraction;
        self.sync_ask_form();
        self.status = match self.current_interaction().map(UiInteractionRequest::kind) {
            Some(InteractionKind::Question { .. })
                if self
                    .current_interaction()
                    .is_some_and(UiInteractionRequest::is_deferred) =>
            {
                "The agent can keep working · answer when ready".to_owned()
            }
            Some(InteractionKind::Question { .. }) => "Answer the agent's question".to_owned(),
            Some(InteractionKind::Permission { tool_name, .. }) => {
                format!("Permission required: {}", sanitize_single_line(tool_name))
            }
            Some(InteractionKind::PlanApproval { .. }) => "Approve the proposed plan".to_owned(),
            Some(InteractionKind::HostCoordination { .. }) => "Review the Host task".to_owned(),
            None => "Interaction required".to_owned(),
        };
    }

    pub(crate) fn respond_to_interaction(
        &mut self,
        response: InteractionResponse,
    ) -> Option<RemoteInteractionReply> {
        let mut remote_reply = None;
        let mut deferred = false;
        if let Some(request) = self.pending_interactions.pop_front() {
            deferred = request.is_deferred();
            remote_reply = Some(request.respond(response));
        }
        self.reset_interaction_input();
        let idle = self.working_since.is_none()
            && self.pending_remote_prompt.is_none()
            && !self.manual_compaction_pending
            && !self.bash_running;
        if self.pending_interactions.is_empty() {
            self.state = if self.remote_turn_uncertain {
                RunState::Uncertain
            } else if idle {
                RunState::Editing
            } else {
                RunState::Running
            };
            self.status = if self.remote_turn_uncertain {
                "Turn state uncertain · Ctrl+C to abort/recover".to_owned()
            } else if deferred {
                // The answers show in the conversation once the agent reads them, which a busy
                // turn does only after its current step.
                "Answers sent · they show here once the agent reads them".to_owned()
            } else if idle {
                "Interaction answered · enter another prompt".to_owned()
            } else {
                "Continuing agent…".to_owned()
            };
        } else {
            self.update_interaction_status();
        }
        remote_reply
    }

    /// Dismiss the non-blocking question on screen. The agent did not wait for it, so dismissing
    /// only drops it from this tab: the turn, if one runs, goes on, and the agent gets no answer.
    pub(crate) fn dismiss_deferred_question(&mut self) {
        if !self
            .current_interaction()
            .is_some_and(UiInteractionRequest::is_deferred)
        {
            return;
        }
        self.remove_pending_interaction(0);
        if self.pending_interactions.is_empty() {
            self.status = "Question dismissed · the agent gets no answer".to_owned();
        }
    }

    pub(crate) fn finish_turn_interactions(&mut self) {
        self.host_tasks.finish_proposal();
    }

    /// Drop what the tab shows of the Core's open requests; the Core keeps them, and they
    /// come back when this tab attaches again.
    pub(crate) fn abandon_interactions(&mut self) {
        self.host_tasks.finish_proposal();
        self.pending_interactions.clear();
        self.reset_interaction_input();
        self.stashed_ask_forms.clear();
    }

    pub(crate) fn follow_output(&mut self) {
        self.scroll_from_bottom = 0;
        self.transcript_frozen_row = None;
        self.transcript_reading_source = None;
    }

    pub(crate) fn append_transcript_notice(&mut self, foreground: &'static str, message: String) {
        // Anchor every notice at the point in the transcript where it was asked for, including
        // between turns and while a run keeps going. A notice never waits for idle to move from a
        // separate tail region into the history.
        self.transcript.anchor_notice(foreground, message);
        self.follow_stream_output();
    }

    /// Follow streamed model output only while the reader is already at the bottom and is not
    /// selecting text. An explicit scroll-up or drag must not be pulled back by a delta.
    pub(crate) fn follow_stream_output(&mut self) {
        if self.scroll_from_bottom == 0 && self.transcript_selection.is_none() {
            self.follow_output();
        }
    }

    /// Moves the reader away from the end and holds that place while output arrives below it.
    ///
    /// The window is remembered by the document row it starts on, the way pi's `ScrollView` keeps
    /// its `scrollTop`: rows that arrive below the window leave that row where it is, so the text
    /// under the reader never moves.
    pub(crate) fn freeze_transcript_scroll(&mut self) {
        self.transcript_frozen_row = Some(self.transcript_top_row());
        self.transcript_reading_source = None;
    }

    /// Freezes the window when the reader stepped away from the end, and follows the output again
    /// once they stepped back to it.
    pub(crate) fn freeze_while_away_from_bottom(&mut self) {
        if self.scroll_from_bottom == 0 {
            self.transcript_frozen_row = None;
            self.transcript_reading_source = None;
        } else {
            self.freeze_transcript_scroll();
        }
    }

    /// The document row the transcript window starts on, from the top of the document.
    pub(crate) fn transcript_top_row(&self) -> usize {
        self.document_rows
            .saturating_sub(self.scroll_from_bottom)
            .saturating_sub(self.transcript_rows.max(1))
    }

    /// Returns a lazy older-page fetch request when the reader scrolled near the top of the
    /// loaded history window (or the initial page is shorter than the viewport).
    pub(crate) fn older_history_prefetch_request(&mut self) -> Option<SessionSettingRequest> {
        if self.older_history_loading
            || self.older_history_failed
            || self.transcript_selection.is_some()
            || self.document_rows == 0
        {
            return None;
        }
        let before = self.older_history_before.as_ref()?;
        let scrolled_up = self.scroll_from_bottom > 0;
        let underfilled = self.document_rows < self.transcript_rows;
        let prefetch_margin = self.transcript_rows.max(24).saturating_mul(3);
        if (!scrolled_up && !underfilled) || self.transcript_top_row() > prefetch_margin {
            return None;
        }
        self.older_history_loading = true;
        Some(SessionSettingRequest::LoadOlderHistory {
            before: before.clone(),
        })
    }

    /// Returns a live sliding-window head trim request when the tab is idle at the bottom and its
    /// accumulated transcript has grown past the live memory ceiling.
    pub(crate) fn live_history_trim_request(&mut self) -> Option<SessionSettingRequest> {
        if !self.can_trim_live_history() {
            return None;
        }
        if self.transcript.text.len() <= self.live_trim_text_threshold
            && self.transcript.tool_details.len() <= self.live_trim_tools_threshold
        {
            return None;
        }
        self.live_trim_in_flight = true;
        Some(SessionSettingRequest::TrimLiveHistory)
    }

    pub(crate) fn can_trim_live_history(&self) -> bool {
        !self.live_trim_in_flight
            && !self.older_history_loading
            && self.state == RunState::Editing
            && self.pending_remote_prompt.is_none()
            && self.transcript.live_bash.is_none()
            && self.scroll_from_bottom == 0
            && self.transcript_selection.is_none()
            && self.search.is_none()
            && self.transcript.card_viewports.is_empty()
            && self.expanded_tool_details.is_empty()
    }

    /// Recomputes the adaptive live-trim threshold from the current transcript footprint so a
    /// recent page that already exceeds the base ceiling does not re-trigger trimming in a loop.
    pub(crate) fn refresh_live_trim_thresholds(&mut self) {
        self.live_trim_text_threshold = LIVE_TRIM_TEXT_BYTES.max(
            self.transcript
                .text
                .len()
                .saturating_add(LIVE_TRIM_TEXT_BYTES / 2),
        );
        self.live_trim_tools_threshold = LIVE_TRIM_TOOL_DETAILS.max(
            self.transcript
                .tool_details
                .len()
                .saturating_add(LIVE_TRIM_TOOL_DETAILS / 2),
        );
    }

    fn frozen_transcript_top(&self) -> Option<usize> {
        // Some input paths still write the offset directly. An offset that no longer matches
        // the anchor is a new position, including a reset to follow the end.
        self.transcript_frozen_row
            .filter(|&row| self.scroll_from_bottom != 0 && row == self.transcript_top_row())
    }

    pub(crate) fn frozen_transcript_source(&self) -> Option<TranscriptSourcePoint> {
        self.frozen_transcript_top()?;
        self.transcript_reading_source
    }

    /// Resolves the window against this frame's document length and viewport before painting.
    pub(crate) fn transcript_offset_for_frame(&self, max_offset: usize) -> usize {
        self.frozen_transcript_top()
            .map_or(self.scroll_from_bottom.min(max_offset), |top| {
                max_offset.saturating_sub(top)
            })
    }

    /// Updates the previous-frame geometry used by subsequent scroll input.
    pub(crate) fn record_transcript_geometry(
        &mut self,
        document_rows: usize,
        viewport_rows: usize,
    ) {
        let max_offset = document_rows.saturating_sub(viewport_rows);
        let offset = self.transcript_offset_for_frame(max_offset);
        self.transcript_frozen_row = self.frozen_transcript_top().map(|row| row.min(max_offset));
        self.scroll_from_bottom = offset;
        self.transcript_rows = viewport_rows.max(1);
        self.document_rows = document_rows;
    }

    /// Keeps the `Auto` scrollbar on screen for [`widgets::scrollbar::AUTO_HIDE_DELAY`] after a
    /// scroll.
    pub(crate) fn mark_transcript_scroll(&mut self, now: Instant) {
        self.transcript_scroll_activity = Some(now);
    }

    /// Drops an expired scroll activity and reports it, so the frame that hid the `Auto` scrollbar
    /// is painted once the delay ran out.
    pub(crate) fn expire_transcript_scroll_activity(&mut self, now: Instant) -> bool {
        let Some(activity) = self.transcript_scroll_activity else {
            return false;
        };
        if now.saturating_duration_since(activity) < widgets::scrollbar::AUTO_HIDE_DELAY {
            return false;
        }
        self.transcript_scroll_activity = None;
        true
    }

    /// Shows `message` over the top-right corner of the frame for `duration`, replacing the flash
    /// still on screen the way pi's container stacks the newest message.
    pub(crate) fn set_flash(&mut self, message: impl Into<String>, duration: Duration) {
        self.flash = Some(Flash {
            message: message.into(),
            until: Instant::now() + duration,
        });
    }

    /// Retains the full diagnostic for the status display and clipboard, with a one-line flash.
    pub(crate) fn report_diagnostic(&mut self, message: &str, duration: Duration) {
        self.status = sanitize_terminal_text(message);
        self.set_flash(sanitize_single_line(message), duration);
    }

    /// Records a command failure in the transcript, flashes a one-line alert,
    /// and keeps a short headline on the status row so narrow terminals do not
    /// spill a second muted copy beneath the transcript notice.
    pub(crate) fn report_command_error(&mut self, headline: &str, detail: &str) {
        let headline = sanitize_single_line(headline);
        let detail = sanitize_terminal_text(detail).trim().to_owned();
        let message = if detail.is_empty() {
            headline.clone()
        } else {
            format!("{headline}: {detail}")
        };
        self.status = headline;
        self.set_flash(sanitize_single_line(&message), Duration::from_secs(5));
        self.append_transcript_notice("error", message);
    }

    /// Drops a flash whose deadline passed and reports it, so the frame that cleared the message is
    /// painted once the copy confirmation ran out.
    pub(crate) fn expire_flash(&mut self, now: Instant) -> bool {
        if self.flash.as_ref().is_none_or(|flash| now < flash.until) {
            return false;
        }
        self.flash = None;
        true
    }

    /// Shows the detailed copy result in the status row and a short flash above the transcript.
    pub(crate) fn report_clipboard_copy(
        &mut self,
        status: String,
        delivery: ClipboardCopyDelivery,
    ) {
        self.status = status;
        self.set_flash(
            match delivery {
                ClipboardCopyDelivery::Copied => CLIPBOARD_COPIED_FLASH,
                ClipboardCopyDelivery::X11Fallback => "Wayland copy failed. Copied to X11",
                ClipboardCopyDelivery::Failed => CLIPBOARD_COPY_FAILED_FLASH,
            },
            CLIPBOARD_FLASH_DURATION,
        );
    }

    pub(crate) fn apply_context_usage(
        &mut self,
        stats: &vanora_core::runtime::SessionStatsSnapshot,
    ) {
        let Some(usage) = stats.context_usage.as_ref() else {
            return;
        };
        if let Some(window) = usage.get("contextWindow").and_then(Value::as_u64) {
            self.context_window = Some(window);
        }
        self.context_percent = usage.get("percent").and_then(Value::as_f64);
    }

    pub(crate) fn resolve_remote_interaction(&mut self, id: u64) {
        self.host_tasks
            .withdraw_proposal(host_tasks::ProposalId(id));
        let Some(index) = self
            .pending_interactions
            .iter()
            .position(|request| request.id() == id)
        else {
            return;
        };
        self.remove_pending_interaction(index);
    }

    fn remove_pending_interaction(&mut self, index: usize) {
        let _ = self.pending_interactions.remove(index);
        let idle = self.working_since.is_none()
            && self.pending_remote_prompt.is_none()
            && !self.manual_compaction_pending
            && !self.bash_running;
        if self.pending_interactions.is_empty() {
            if self.state == RunState::AwaitingInteraction {
                self.state = if self.remote_turn_uncertain {
                    RunState::Uncertain
                } else if idle {
                    RunState::Editing
                } else {
                    RunState::Running
                };
                self.status = if self.remote_turn_uncertain {
                    "Turn state uncertain · Ctrl+C to abort/recover".to_owned()
                } else if idle {
                    "Interaction resolved · enter another prompt".to_owned()
                } else {
                    "Continuing agent…".to_owned()
                };
            }
            self.reset_interaction_input();
        } else if index == 0 {
            self.reset_interaction_input();
            self.update_interaction_status();
        }
    }
}
