//! Interaction replies, tool detail focus, transcript scrolling and flash messages.

use super::*;

impl App {
    pub(crate) fn reset_interaction_input(&mut self) {
        self.interaction_input.clear();
        self.interaction_cursor = 0;
        self.interaction_vertical_column = None;
        self.interaction_choice = 0;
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

    /// Flips every tool card and summary card at once; F4 still browses and flips one tool card
    /// at a time.
    pub(crate) fn toggle_all_tool_details(&mut self) {
        self.all_tool_details_expanded = !self.all_tool_details_expanded;
        self.expanded_tool_details.clear();
        self.summary_cards_expanded = self.all_tool_details_expanded;
        self.toggled_summary_cards.clear();
        self.show_streaming_tool_details = self.all_tool_details_expanded;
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
            self.status = if self.streaming_tool_calls.is_empty() {
                "No tool calls to browse".to_owned()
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
        if !self.expanded_tool_details.remove(&id) {
            self.expanded_tool_details.insert(id);
        }
        self.reveal_focused_tool_detail = true;
        self.follow_output();
        self.status =
            "Tool call focus · ↑/↓ or j/k move · Enter show/hide · ←/→ hide/show · PgUp/PgDn scroll · Esc return".to_owned();
    }

    pub(crate) fn toggle_tool_detail_by_id(&mut self, id: u64) {
        let ids = self.tool_detail_ids();
        let Some(index) = ids.iter().position(|candidate| *candidate == id) else {
            return;
        };
        self.tool_detail_focus = Some(index);
        self.reveal_focused_tool_detail = true;
        if !self.expanded_tool_details.remove(&id) {
            self.expanded_tool_details.insert(id);
            self.status = "Tool details shown · Click or Enter to hide".to_owned();
        } else {
            self.status = "Tool details hidden · Click or Enter to show".to_owned();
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
        let target = if self.show_todos {
            TranscriptScroll::Todos
        } else if self.show_goal {
            TranscriptScroll::Goal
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
        if expanded {
            self.expanded_tool_details.insert(id);
        } else {
            self.expanded_tool_details.remove(&id);
        }
        self.reveal_focused_tool_detail = true;
        self.follow_output();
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
        self.status = match self.current_interaction().map(UiInteractionRequest::kind) {
            Some(InteractionKind::Question { .. }) => "Answer the agent's question".to_owned(),
            Some(InteractionKind::Permission { tool_name, .. }) => {
                format!("Permission required: {}", sanitize_single_line(tool_name))
            }
            Some(InteractionKind::PlanApproval { .. }) => "Approve the proposed plan".to_owned(),
            None => "Interaction required".to_owned(),
        };
    }

    pub(crate) fn respond_to_interaction(
        &mut self,
        response: InteractionResponse,
    ) -> Option<RemoteInteractionReply> {
        let mut remote_reply = None;
        if let Some(request) = self.pending_interactions.pop_front() {
            match request.respond(response) {
                Ok(reply) => remote_reply = reply,
                Err(error) => {
                    self.transcript.push_str(&format!(
                        "\n[interaction error] {}\n",
                        sanitize_terminal_text(&format!("{error:#}"))
                    ));
                }
            }
        }
        self.reset_interaction_input();
        if self.pending_interactions.is_empty() {
            self.state = if self.remote_turn_uncertain {
                RunState::Uncertain
            } else {
                RunState::Running
            };
            self.status = if self.remote_turn_uncertain {
                "Turn state uncertain · Ctrl+C to abort/recover".to_owned()
            } else {
                "Continuing agent…".to_owned()
            };
        } else {
            self.update_interaction_status();
        }
        remote_reply
    }

    pub(crate) fn abandon_interactions(&mut self) {
        while let Some(request) = self.pending_interactions.pop_front() {
            deny_or_drop_interaction(request);
        }
        self.reset_interaction_input();
    }

    pub(crate) fn follow_output(&mut self) {
        self.scroll_from_bottom = 0;
        self.transcript_frozen_row = None;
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
    }

    /// Freezes the window when the reader stepped away from the end, and follows the output again
    /// once they stepped back to it.
    pub(crate) fn freeze_while_away_from_bottom(&mut self) {
        if self.scroll_from_bottom == 0 {
            self.transcript_frozen_row = None;
        } else {
            self.freeze_transcript_scroll();
        }
    }

    /// The document row the transcript window starts on, from the top of the document.
    fn transcript_top_row(&self) -> usize {
        self.document_rows
            .saturating_sub(self.scroll_from_bottom)
            .saturating_sub(self.transcript_rows.max(1))
    }

    fn frozen_transcript_top(&self) -> Option<usize> {
        // Some input paths still write the offset directly. An offset that no longer matches
        // the anchor is a new position, including a reset to follow the end.
        self.transcript_frozen_row
            .filter(|&row| self.scroll_from_bottom != 0 && row == self.transcript_top_row())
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

    /// Drops a flash whose deadline passed and reports it, so the frame that cleared the message is
    /// painted once the copy confirmation ran out.
    pub(crate) fn expire_flash(&mut self, now: Instant) -> bool {
        if self.flash.as_ref().is_none_or(|flash| now < flash.until) {
            return false;
        }
        self.flash = None;
        true
    }

    /// Records the outcome of a finished clipboard copy: the status row keeps the detailed reason,
    /// and the flash gives the two-word confirmation pi shows over the fullscreen transcript.
    pub(crate) fn report_clipboard_copy(&mut self, status: String, copied: bool) {
        self.status = status;
        self.set_flash(
            if copied {
                CLIPBOARD_COPIED_FLASH
            } else {
                CLIPBOARD_COPY_FAILED_FLASH
            },
            CLIPBOARD_FLASH_DURATION,
        );
    }

    pub(crate) fn apply_context_usage(&mut self, stats: &vanora_core::SessionStatsSnapshot) {
        let Some(usage) = stats.context_usage.as_ref() else {
            return;
        };
        if let Some(window) = usage.get("contextWindow").and_then(Value::as_u64) {
            self.context_window = Some(window);
        }
        self.context_percent = usage.get("percent").and_then(Value::as_f64);
    }

    pub(crate) fn resolve_remote_interaction(&mut self, id: u64) {
        let Some(index) = self
            .pending_interactions
            .iter()
            .position(|request| request.remote_id() == Some(id))
        else {
            return;
        };
        self.remove_pending_interaction(index);
    }

    pub(crate) fn resolve_local_interaction(&mut self, id: u64) {
        let Some(index) = self
            .pending_interactions
            .iter()
            .position(|request| request.local_id() == Some(id))
        else {
            return;
        };
        self.remove_pending_interaction(index);
    }

    fn remove_pending_interaction(&mut self, index: usize) {
        self.pending_interactions.remove(index);
        if self.pending_interactions.is_empty() {
            if self.state == RunState::AwaitingInteraction {
                self.state = if self.remote_turn_uncertain {
                    RunState::Uncertain
                } else {
                    RunState::Running
                };
                self.status = if self.remote_turn_uncertain {
                    "Turn state uncertain · Ctrl+C to abort/recover".to_owned()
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
