//! The per-tab `App` state and its core methods.

use super::*;

mod agent_events;
mod agents;
mod ask_form;
mod model_catalog;
mod prompt_edit;
mod side_question;
mod view_state;
mod worker_events;

pub(crate) use agent_events::*;
pub(crate) use agents::*;
pub(crate) use ask_form::*;
pub(crate) use model_catalog::*;
pub(crate) use side_question::*;

/// Pi's warning when an Anthropic subscription credential may bill extra usage.
pub(crate) const ANTHROPIC_SUBSCRIPTION_AUTH_WARNING: &str = "Anthropic subscription auth is active. Third-party harness usage draws from extra usage and is billed per token, not your Claude plan limits. Manage extra usage at https://claude.ai/settings/usage. Disable this warning in /settings.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RunState {
    Connecting,
    Editing,
    Running,
    AwaitingInteraction,
    Cancelling,
    Uncertain,
    Unavailable,
}

/// A short message the frame composites over the top-right corner until `until`.
pub(crate) struct Flash {
    pub(crate) message: String,
    pub(crate) until: Instant,
}

/// Converts wheel events into line counts. `auto` follows the event velocity the way pi's
/// `WheelScrollAccelerator` does: a slow notch moves one line, a fast spin up to six.
pub(crate) struct WheelScrollAccelerator {
    pub(crate) last_time: Option<Instant>,
    pub(crate) last_direction: i8,
    pub(crate) average_gap_ms: Option<f32>,
    pub(crate) carry: f32,
}

impl Default for WheelScrollAccelerator {
    fn default() -> Self {
        Self {
            last_time: None,
            last_direction: 0,
            average_gap_ms: None,
            carry: 0.0,
        }
    }
}

impl WheelScrollAccelerator {
    /// The positive line count for a wheel event in `direction` at `now`.
    pub(crate) fn next(&mut self, direction: i8, now: Instant) -> usize {
        if self.last_direction != direction
            || self
                .last_time
                .is_none_or(|last| now.duration_since(last).as_millis() > 200)
        {
            self.last_time = Some(now);
            self.last_direction = direction;
            self.average_gap_ms = None;
            self.carry = 0.0;
            return 1;
        }
        let gap = now
            .duration_since(self.last_time.expect("the last event is present"))
            .as_millis() as f32;
        self.last_time = Some(now);
        if gap < 5.0 {
            return 1;
        }
        let average = self
            .average_gap_ms
            .map_or(gap, |previous| (previous + gap) / 2.0);
        self.average_gap_ms = Some(average);
        let lines = (100.0 / average).clamp(1.0, 6.0) + self.carry;
        let whole = lines.floor();
        self.carry = lines - whole;
        (whole as usize).max(1)
    }
}

/// A model chosen while the agent worked: the run keeps its model, and this one takes over once
/// it ends.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct NextRunModel {
    /// `provider/model`, the way the model picker and `/model` name it.
    pub(crate) value: String,
    pub(crate) speed: ModelSpeed,
}

/// A hyperlink hit recorded on left mouse down, awaiting a non-dragged release.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PressedHyperlink {
    pub(crate) column: u16,
    pub(crate) row: u16,
    pub(crate) url: String,
}

pub(crate) struct App {
    pub(crate) provider_label: String,
    pub(crate) api_label: Option<String>,
    pub(crate) model_label: String,
    pub(crate) model_speed: Option<ModelSpeed>,
    pub(crate) session_name: Option<String>,
    pub(crate) session_name_pending: bool,
    pub(crate) session_info_pending: bool,
    /// A `/sandbox` subcommand is running off the event loop.
    pub(crate) sandbox_command_pending: bool,
    pub(crate) model_switch_pending: bool,
    pub(crate) model_switch_uncertain: bool,
    /// Set while the tab's session runs on the signed-out placeholder model: prompts stay in the
    /// editor until `/login` or `/model` selects a model with a credential.
    pub(crate) needs_login: bool,
    /// A `provider/model` the main loop switches this tab to, set when a login finishes while
    /// the tab is signed out.
    pub(crate) pending_login_model: Option<String>,
    /// The model switch in progress was started by a login, so finishing it is the sign-in,
    /// whichever arrives first: its reply or the Core's own report of the new model.
    pub(crate) signing_in: bool,
    /// The model chosen with `/model` while the agent worked, which the main loop switches to
    /// once the run ends.
    pub(crate) next_run_model: Option<NextRunModel>,
    /// The thinking level chosen while the agent worked, set after [`Self::next_run_model`] once
    /// the run ends.
    pub(crate) next_run_thinking: Option<ThinkingSelection>,
    pub(crate) thinking_selection: ThinkingSelection,
    pub(crate) reasoning_deadline_ms: Option<u64>,
    pub(crate) thinking_switch_pending: bool,
    pub(crate) thinking_switch_uncertain: bool,
    pub(crate) auto_compaction_enabled: bool,
    pub(crate) compaction_trigger_percent: Option<u8>,
    pub(crate) compaction_threshold_path: Option<PathBuf>,
    pub(crate) auto_retry_enabled: bool,
    pub(crate) ultracode_enabled: bool,
    pub(crate) retry_status: Option<RetryStatus>,
    pub(crate) agent_setting_pending: Option<AutoAgentSetting>,
    pub(crate) agent_setting_sync_id: Option<u64>,
    pub(crate) agent_setting_sync_owner: Option<usize>,
    pub(crate) shared_agent_setting_pending: Option<SharedAgentSettingPending>,
    pub(crate) agent_setting_uncertain: HashSet<AutoAgentSetting>,
    pub(crate) manual_compaction_pending: bool,
    pub(crate) manual_compaction_uncertain: bool,
    /// Whether a running turn is compacting its own context. Compaction inside a turn can take a
    /// while, so the working row names it instead of looking stalled; the checkpoint it writes is
    /// reported in the transcript when it ends.
    pub(crate) automatic_compaction_active: bool,
    /// Result of the last run or manual compaction, reported to the terminal until
    /// the next run starts.
    pub(crate) program_outcome: ProgramOutcome,
    pub(crate) task_completion_notification_mode: TaskCompletionNotificationMode,
    pub(crate) notification_prompt: Option<String>,
    pub(crate) notification_assistant_text: Option<String>,
    pub(crate) notification_stop_reason: Option<String>,
    pub(crate) notification_error: Option<String>,
    /// Queue requests sent to the session that have not been acknowledged yet. Every
    /// submission is accepted, so more than one can be in flight.
    pub(crate) pending_queue_inputs: Vec<QueuedInputRequest>,
    pub(crate) uncertain_queue_drafts: Vec<QueuedInputRequest>,
    pub(crate) queue_input_uncertain: bool,
    pub(crate) prompt: String,
    pub(crate) keymap: keymap::KeymapCell,
    pub(crate) show_thinking_blocks: bool,
    pub(crate) notice_cache_misses: bool,
    pub(crate) notice_cache_warming: bool,
    pub(crate) notice_compaction_costs: bool,
    pub(crate) notice_reasoning_drops: bool,
    pub(crate) show_tips: bool,
    pub(crate) tip_seed: usize,
    /// Diagnostics of the previous assistant reply, for Pi's new-loss comparison.
    pub(crate) last_dropped_reasoning: Option<DroppedReasoning>,
    /// Prompt cache read tokens from the previous turn in this session.
    pub(crate) last_turn_cache_read_tokens: Option<u64>,
    pub(crate) editor_padding_x: usize,
    pub(crate) output_pad: usize,
    pub(crate) autocomplete_max_visible: usize,
    pub(crate) quiet_startup: bool,
    pub(crate) double_escape_action: preferences::DoubleEscapeAction,
    pub(crate) tree_filter_mode: SessionTreeFilter,
    pub(crate) enable_skill_commands: bool,
    pub(crate) show_images: bool,
    pub(crate) image_width_cells: usize,
    pub(crate) auto_resize_images: bool,
    pub(crate) remote_image_auto_resize_known: bool,
    pub(crate) block_images: bool,
    pub(crate) show_hardware_cursor: bool,
    pub(crate) show_terminal_progress: bool,
    pub(crate) scrollbar_mode: preferences::ScrollbarMode,
    pub(crate) copy_on_select: bool,
    /// Wheel scroll rows per notch; `None` keeps the automatic three-row step.
    pub(crate) wheel_scroll_lines: Option<usize>,
    /// The velocity state for `wheel_scroll_lines = None` (`auto`).
    pub(crate) wheel_accelerator: WheelScrollAccelerator,
    /// The resource groups the startup header lists, in Context/Skills/Prompts/Themes order.
    pub(crate) startup_resources: Vec<(String, Vec<String>)>,
    /// The context files a conversation on this machine's Core loads, which the startup header
    /// lists with the Core's skills and prompts. A conversation on another host lists none.
    pub(crate) startup_context: Option<Vec<String>>,
    /// Thinking runs whose visibility is flipped from `show_thinking_blocks`, by run index.
    pub(crate) toggled_thinking_runs: HashSet<usize>,
    /// Whether summary cards start expanded; the expand key flips this default with the tool
    /// cards, the way pi's `toolOutputExpanded` opens every expandable component at once.
    pub(crate) summary_cards_expanded: bool,
    /// Summary cards whose expansion is flipped from `summary_cards_expanded`, by entry id.
    pub(crate) toggled_summary_cards: HashSet<EntryId>,
    pub(crate) cursor: usize,
    pub(crate) prompt_vertical_column: Option<usize>,
    pub(crate) prompt_undo: Vec<PromptSnapshot>,
    pub(crate) prompt_redo: Vec<PromptSnapshot>,
    pub(crate) prompt_pastes: BTreeMap<u64, Arc<str>>,
    pub(crate) prompt_paste_counter: u64,
    pub(crate) last_prompt_edit_was_word: bool,
    pub(crate) prompt_kill_ring: KillRing,
    pub(crate) last_prompt_action: PromptAction,
    pub(crate) prompt_yank_byte_range: Option<(usize, usize)>,
    pub(crate) prompt_jump: Option<PromptJumpDirection>,
    pub(crate) last_ctrl_c: Option<Instant>,
    pub(crate) last_escape: Option<Instant>,
    /// The copy confirmation the frame composites over the top-right corner, if one is still live.
    pub(crate) flash: Option<Flash>,
    pub(crate) prompt_history: VecDeque<String>,
    pub(crate) prompt_history_index: Option<usize>,
    pub(crate) prompt_history_draft: Option<PromptHistoryDraft>,
    pub(crate) prompt_autocomplete_request: Option<PromptAutocompleteKey>,
    pub(crate) prompt_autocomplete_request_id: u64,
    pub(crate) prompt_autocomplete_task: Option<tokio::task::AbortHandle>,
    pub(crate) prompt_autocomplete_menu: Option<PromptAutocompleteMenu>,
    pub(crate) pending_paste_autocomplete: bool,
    pub(crate) model_autocomplete_items: Vec<PromptAutocompleteItem>,
    pub(crate) host_autocomplete_items: Arc<[PromptAutocompleteItem]>,
    pub(crate) thinking_autocomplete_items: Vec<PromptAutocompleteItem>,
    /// The per-model thinking levels loaded with the session settings.
    pub(crate) model_thinking_levels: BTreeMap<String, ThinkingSelection>,
    pub(crate) prompt_resource_items: Vec<PromptAutocompleteItem>,
    /// The Core's `get_commands` reply, from which `prompt_resource_items` is
    /// drawn as the skill-commands preference allows.
    pub(crate) command_catalog: Value,
    pub(crate) current_model_value: Option<String>,
    /// The `defaultModel` setting last read from or written to the user settings file.
    pub(crate) default_model_value: Option<String>,
    pub(crate) last_assistant_text: Option<String>,
    /// Provider-reported model of the last assistant response when it differed
    /// from the selected model, such as an OpenRouter router picking a concrete
    /// model.
    pub(crate) last_routed_model: Option<String>,
    pub(crate) pending_images: Vec<RawImageContent>,
    pub(crate) pending_image_previews: RefCell<PromptImagePreviews>,
    pub(crate) pending_image_source_bytes: usize,
    pub(crate) transcript: Transcript,
    pub(crate) status: String,
    pub(crate) clipboard_paste_focus: Option<ClipboardPasteTarget>,
    pub(crate) clipboard_focus_version: u64,
    pub(crate) feedback_focused: bool,
    pub(crate) last_cache_hit_rate: Option<f64>,
    /// How fast the model wrote its last timed response.
    pub(crate) token_speed: TokenSpeed,
    /// What the account's plan has left, when the current provider reports it; the band shows it
    /// in place of the session's cost.
    pub(crate) plan_quota: Option<vanora_core::runtime::PlanQuota>,
    /// The quota window the reader clicked through to; `None` shows the one that runs out first.
    pub(crate) plan_quota_window: Option<usize>,
    /// Only the latest local fetch may update the currently selected account.
    plan_quota_fetch: Option<u64>,
    pub(crate) context_window: Option<u64>,
    pub(crate) context_percent: Option<f64>,
    /// The session's spend, which the band shows when the provider reports no plan quota.
    pub(crate) session_cost: f64,
    /// Queued steering texts reported by a remote session snapshot.
    pub(crate) remote_queue_steering: Vec<String>,
    /// Queued follow-up texts reported by a remote session snapshot.
    pub(crate) remote_queue_follow_up: Vec<String>,
    /// Whether the current provider credential is a subscription (OAuth) credential.
    pub(crate) subscription_credential: bool,
    /// Whether `warnings.anthropicExtraUsage` may warn about paid extra usage.
    pub(crate) anthropic_extra_usage_warning: bool,
    /// Set after this app has appended the Anthropic extra-usage warning.
    pub(crate) anthropic_warning_shown: bool,
    pub(crate) spinner_frame: usize,
    /// When the current agent pass started, for the working row's timer.
    pub(crate) working_since: Option<Instant>,
    /// The model turns since the reader's last message, the current one included. The runtime
    /// numbers turns per agent pass, so its own number starts again at 1 with every automatic goal
    /// continuation; this count runs on until the reader writes again.
    pub(crate) turns_since_message: usize,
    /// Whether a model turn has started and not yet ended, so a message the reader sent at its
    /// start counts it as the first turn since the message.
    pub(crate) turn_open: bool,
    /// Set when this tab painted an idle prompt on submit and is still waiting for the runtime's
    /// matching user message event.
    pub(crate) painted_submitted_prompt: bool,
    pub(crate) painted_submitted_prompt_text: Option<String>,
    /// Set between a user `MessageStart` and its `MessageEnd`, so synthetic bare `MessageEnd`
    /// records such as `!bash` persistence do not paint a user band.
    pub(crate) user_message_open: bool,
    pub(crate) streaming_thinking: BTreeMap<usize, StreamingThinkingContent>,
    pub(crate) streaming_text_content: Option<StreamingTextContent>,
    /// Streamed text blocks closed early when another content block started; their final TextEnd
    /// can still correct or complete them in place.
    pub(crate) closed_streaming_text: BTreeMap<usize, ClosedStreamingText>,
    pub(crate) retry_stream_start_offset: Option<usize>,
    /// The next visible block of the reply needs a spacer before it.
    assistant_needs_spacer: bool,
    pub(crate) state: RunState,
    pub(crate) goal_state: GoalState,
    pub(crate) plan_active: bool,
    /// The preset reported by the owning session; `None` until its first state event.
    pub(crate) permission_preset: Option<PermissionPreset>,
    /// The sandbox and approval axes reported by the owning session.
    pub(crate) permission_settings: Option<RpcPermissionSettings>,
    pub(crate) todo_state: TodoState,
    /// The pinned plan folded to its one-row rule; it shows its steps by default.
    pub(crate) plan_collapsed: bool,
    pub(crate) show_todos: bool,
    pub(crate) todos_scroll_from_bottom: usize,
    /// The `/session` page, shown in place of the transcript: one page at a time, closed by Esc
    /// like the other panels, and never written into the conversation.
    pub(crate) show_info_page: bool,
    pub(crate) info_page_scroll_from_bottom: usize,
    /// What the `/session` page shows, from the last time it was read.
    pub(crate) session_page: Option<SessionPage>,
    pub(crate) goal_confirmation: Option<GoalConfirmation>,
    /// Only a stopped goal present when the tab opens offers a resume prompt.
    pub(crate) goal_state_received: bool,
    /// A draft opened for one goal can outlive that goal on another peer.
    pub(crate) goal_editor: Option<GoalEditor>,
    pub(crate) goal_edit_request: Option<u64>,
    pub(crate) goal_creation_request: Option<GoalDraft>,
    pub(crate) loading_goal_objective: Option<u64>,
    pub(crate) goal_read_request: Option<u64>,
    pub(crate) expanded_tool_details: HashSet<u64>,
    pub(crate) all_tool_details_expanded: bool,
    pub(crate) tool_detail_focus: Option<usize>,
    pub(crate) reveal_focused_tool_detail: bool,
    /// A card that just expanded or collapsed, with the row of the transcript window its top
    /// border was on: the next frame keeps it on that row, so the card grows or shrinks in place
    /// instead of the window following the end of the document.
    pub(crate) card_anchor: Option<(u64, usize)>,
    /// The tool cards the last frame painted, for a keyboard toggle to anchor the card it flips.
    pub(crate) last_tool_cards: Vec<ToolCardHit>,
    /// Text selected inside a card's viewport, held in the card body's own rows.
    pub(crate) card_selection: Option<CardSelection>,
    /// The card whose scrollbar thumb the pointer holds, with the thumb row it grabbed.
    pub(crate) card_scrollbar_drag: Option<(u64, usize)>,
    /// A selection drag held past a card viewport's edge: the card, the direction it scrolls, and
    /// when it last scrolled.
    pub(crate) card_autoscroll: Option<(u64, i8, Instant)>,
    /// A copy-on-select copy queued by the release that made the selection.
    pub(crate) pending_selection_copy: Option<PendingSelectionCopy>,
    /// The tab's side questions, oldest first: the ones asked here and the ones its session kept.
    pub(crate) side_questions: Vec<SideQuestion>,
    /// The side question the card above the editor shows, until Esc closes it.
    pub(crate) shown_side_question_id: Option<u64>,
    /// The `/btw` history list, while it is open.
    pub(crate) side_question_picker: Option<SideQuestionPicker>,
    /// The session whose kept side questions the history was loaded from.
    pub(crate) side_question_history_session: Option<String>,
    /// The full working directory a press on the status band's path selected, highlighted there
    /// until it is copied or another press drops it.
    pub(crate) band_path_selection: Option<String>,
    /// The "Compact the context?" confirmation the band's compaction icon opens: the option it
    /// selects, compacting first.
    pub(crate) compact_confirm: Option<usize>,
    pub(crate) session_share_pending: bool,
    pub(crate) bug_report_prompt: Option<crate::bug_report::BugReportPrompt>,
    pub(crate) bug_report_pending: bool,
    pub(crate) self_update_pending: bool,
    pub(crate) available_update: Option<vanora_core::runtime::self_update::UpdateNotice>,
    /// When the tab opened: the mascot's poses are timed from it.
    pub(crate) mascot_epoch: Instant,
    pub(crate) next_side_question_id: u64,
    pub(crate) scroll_from_bottom: usize,
    /// The document row the frozen window starts on, held still while new output grows the
    /// document below it.
    ///
    /// Only a reader who scrolled away from the end sets it; a frame that merely repositions a
    /// follow-to-bottom reader leaves it `None`. It is a row from the top of the document, not a
    /// row from the end, so output arriving below the window cannot move it. pi's `ScrollView`
    /// keeps its `scrollTop` the same way and only clamps it to the new maximum, which is what
    /// keeps a scrolled-up reader from jittering as deltas land.
    pub(crate) transcript_frozen_row: Option<usize>,
    /// Source at the top of the frozen window when the row has a source mapping.
    pub(crate) transcript_reading_source: Option<TranscriptSourcePoint>,
    /// The transcript rows the last painted frame had room for, which is what a page step
    /// scrolls by.
    pub(crate) transcript_rows: usize,
    /// The transcript drag selection, in document rows and columns.
    pub(crate) transcript_selection: Option<TranscriptSelection>,
    /// The prompt screen selection: the grapheme ends of a drag inside the input rows.
    pub(crate) prompt_selection: Option<PromptSelection>,
    /// Set while a transcript drag past the window edge scrolls one row per interval.
    pub(crate) transcript_autoscroll: Option<TranscriptAutoScroll>,
    /// The last left press that started a transcript selection, which counts the clicks a double
    /// or triple click needs.
    pub(crate) transcript_last_click: Option<TranscriptClick>,
    /// The open transcript search, `None` while the prompt editor owns the keys.
    pub(crate) search: Option<TranscriptSearch>,
    /// The standalone project history page displayed in this tab.
    pub(crate) history_search: Option<history_search::Browser>,
    /// A `/search` query waiting for the event loop to open its own history search tab.
    pub(crate) pending_history_search: Option<String>,
    /// Set when the search opens before the frame that reports the text it matches against.
    pub(crate) search_pending_refresh: bool,
    /// The search match the last left press landed inside, by index, which the release makes the
    /// current match when the press stayed a click rather than becoming a drag.
    pub(crate) search_match_press: Option<usize>,
    /// Where in the transcript's text the open search should land once a frame has laid it out:
    /// the first match at or after this point becomes the current one.
    pub(crate) pending_search_anchor: Option<usize>,
    /// The history search match this tab asked to open, until its session's tab is placed.
    pub(crate) search_open: Option<history_search::HistoryPick>,
    /// The id of the tab whose history search opened this tab. Esc at this tab's root view closes
    /// it and returns there.
    pub(crate) return_to_search: Option<usize>,
    /// The plain text of every transcript document row the last painted frame drew from, which is
    /// what an open search matches against.
    pub(crate) last_transcript_text: TranscriptText,
    /// The next frame should collect fresh transcript rows for /debug.
    pub(crate) debug_log_pending: bool,
    /// The document rows the last painted frame drew from, which is what a prompt jump measures by
    /// and does not need the plain text for.
    pub(crate) document_rows: usize,
    /// The document row that starts each user prompt of the last painted frame, in document order,
    /// which is what a prompt jump scrolls to.
    pub(crate) last_user_prompt_rows: Vec<usize>,
    /// The clickable link labels the last painted transcript frame drew, in screen cells.
    pub(crate) last_hyperlink_hits: Vec<HyperlinkHit>,
    /// The hyperlink a left press landed on, activated on release when no drag occurred.
    pub(crate) hyperlink_press: Option<PressedHyperlink>,
    /// HTML preview id queued by a single-click on a preview card, opened by the event loop.
    pub(crate) pending_preview_open: Option<String>,
    /// Set while a left press that landed on the transcript scrollbar is dragging it.
    pub(crate) transcript_scrollbar_drag: bool,
    /// Track rows between the pointer and the top of the thumb when the drag started.
    pub(crate) transcript_scrollbar_grab: usize,
    /// When the transcript last scrolled, which keeps the `Auto` scrollbar on screen briefly.
    pub(crate) transcript_scroll_activity: Option<Instant>,
    /// The screen cell the newest pointer report landed on: a bare pointer move updates it and the
    /// scrollbar hover reads it, so a `Moved` report never starts a selection or a click.
    pub(crate) pointer: Option<(u16, u16)>,
    /// The text the last transcript paint extracted from the document, reused while a frame paints
    /// the same lines.
    /// The overlay rows the last frame built, with the state they were built from, so a frame with
    /// nothing new to show reuses them instead of sanitizing, styling and wrapping them again.
    pub(crate) pending_interactions: VecDeque<UiInteractionRequest>,
    pub(crate) pending_remote_prompt: Option<PendingRemotePrompt>,
    pub(crate) remote_turn_uncertain: bool,
    /// The history reload in flight follows a change Core announced in order,
    /// not an event gap, so a run in progress lost no output.
    pub(crate) history_changed_refresh: bool,
    /// Cursor for the next older persisted history page above the currently loaded transcript.
    pub(crate) older_history_before: Option<String>,
    /// Whether an older persisted history page fetch is currently in flight.
    pub(crate) older_history_loading: bool,
    /// Whether the last older history fetch failed; cleared when history reloads or reconnects.
    pub(crate) older_history_failed: bool,
    /// Whether a live sliding-window head trim request is currently in flight.
    pub(crate) live_trim_in_flight: bool,
    /// Adaptive byte threshold before triggering the next idle live-transcript head trim.
    pub(crate) live_trim_text_threshold: usize,
    /// Adaptive tool-card count threshold before triggering the next idle live-transcript trim.
    pub(crate) live_trim_tools_threshold: usize,
    pub(crate) interaction_input: String,
    pub(crate) interaction_cursor: usize,
    pub(crate) interaction_vertical_column: Option<usize>,
    pub(crate) interaction_choice: usize,
    /// The reader's progress through the `ask` form on screen.
    pub(crate) ask_form: AskForm,
    /// Forms put aside while another interaction shows first, kept until they show again.
    pub(crate) stashed_ask_forms: Vec<AskForm>,
    pub(crate) remote_access: Option<RemoteAccess>,
    /// The conversation runs on this machine's Core, so the tab reads and saves this machine's
    /// settings and behaves as a terminal running its own sessions did.
    pub(crate) local_core: bool,
    pub(crate) remote_provider_auth: Option<super::login::RemoteProviderAuth>,
    pub(crate) access_panel: Option<AccessPanel>,
    pub(crate) model_picker: Option<ModelPicker>,
    pub(crate) role_model_picker: Option<role_models::RoleModelPicker>,
    pub(crate) model_picker_scope: ModelScope,
    pub(crate) model_catalog_refresh: Option<ModelCatalogRefreshRequest>,
    pub(crate) next_model_catalog_refresh_id: u64,
    pub(crate) model_catalog_refresh_sink: Option<ModelCatalogRefreshSink>,
    pub(crate) tui_plugins: tui_plugins::TabPlugins,
    pub(crate) theme_picker: Option<ThemePicker>,
    pub(crate) permission_preset_picker: Option<PermissionPresetPicker>,
    pub(crate) thinking_picker: Option<ThinkingPicker>,
    pub(crate) model_thinking_picker: Option<ModelThinkingPicker>,
    pub(crate) login: Option<login::LoginUi>,
    /// The `/im` setup wizard, when the user opened it.
    pub(crate) im_setup: Option<im_setup::ImSetupUi>,
    pub(crate) mcp_picker: Option<mcp_picker::McpPicker>,
    pub(crate) project_picker: Option<project_picker::ProjectPicker>,
    pub(crate) host_picker: Option<hosts::HostPicker>,
    pub(crate) host_tasks: host_tasks::TaskUi,
    pub(crate) session_picker: Option<SessionPicker>,
    /// The newest `/resume` listing; rows from a superseded request are dropped.
    pub(crate) session_picker_request_id: u64,
    pub(crate) settings_picker: Option<SettingsPicker>,
    pub(crate) frame_margins_draft: Option<preferences::FrameMargins>,
    pub(crate) compaction_threshold_draft: Option<CompactionThresholdDraft>,
    pub(crate) warnings_picker: Option<WarningsPicker>,
    pub(crate) trust_picker: Option<TrustPicker>,
    pub(crate) plugin_panel: Option<crate::plugin_panel::Panel>,
    pub(crate) local_workspace_trust: Option<trust_prompt::WorkspaceTrustPrompt>,
    pub(crate) scoped_models: Vec<ScopedModel>,
    pub(crate) scoped_model_pins: Vec<ScopedModel>,
    pub(crate) scoped_model_options: Vec<ScopedModelOption>,
    pub(crate) scoped_models_editor: Option<ScopedModelsEditor>,
    /// The scoped-models editor's search row; `/scoped-models` resets it on open.
    pub(crate) scoped_models_query: LineEditor,
    pub(crate) durable_panel: Option<DurablePanel>,
    pub(crate) pending_resume_session: Option<SessionResumeTarget>,
    pub(crate) branch_picker: Option<BranchPicker>,
    /// The `/checkpoint` picker: the restore points, then the scope of the chosen one.
    pub(crate) checkpoint_picker: Option<crate::checkpoint::CheckpointPicker>,
    /// The `/checkpoint` preview or conflict, which the dock draws in place of the picker.
    pub(crate) checkpoint_dialog: Option<crate::checkpoint::CheckpointDialog>,
    pub(crate) branch_summary_picker: Option<BranchSummaryPicker>,
    /// The custom instructions editor reached from the summary selector.
    pub(crate) branch_summary_editor: Option<BranchSummaryEditor>,
    /// `branchSummary.skipPrompt`: jump without the selector and never summarize.
    pub(crate) branch_summary_skip_prompt: bool,
    pub(crate) subagent_runs: Vec<BackgroundSubagentSnapshot>,
    pub(crate) workflow_runs: Vec<WorkflowRunSnapshot>,
    pub(crate) background_processes: Vec<BackgroundProcessSnapshot>,
    /// Workflow launch calls that may not have published a run yet.
    pub(crate) workflow_launches: HashSet<String>,
    pub(crate) unread_subagent_runs: HashSet<String>,
    pub(crate) sidebar_dismissed: bool,
    /// Explicitly opened with /sidebar or Ctrl-B, so it stays open without an active run.
    pub(crate) sidebar_forced: bool,
    pub(crate) sidebar_focused: bool,
    /// The selected sidebar entry, kept by agent so it stays put while the list changes.
    pub(crate) sidebar_selection: Option<AgentKey>,
    /// Agent tabs follow their owning session in the strip and share its worker and histories.
    pub(crate) agent_tabs: indexmap::IndexMap<AgentKey, AgentTab>,
    /// The selected agent tab, or `None` for the session itself.
    pub(crate) agent_view: Option<AgentKey>,
    /// Where the composer sends the next message instead of the session.
    pub(crate) subagent_steer: Option<SubagentSteer>,
    /// The agent page's scroll, in rows from its bottom.
    pub(crate) sidebar_preview_scroll_from_bottom: usize,
    /// The run a first stop key asked to stop, and when.
    pub(crate) stop_armed: Option<(String, Instant)>,
    /// The last sidebar entry clicked, and when, which a second click opens.
    pub(crate) sidebar_last_click: Option<(AgentKey, Instant)>,
    /// The first sidebar row on screen, which the last frame settled on.
    pub(crate) sidebar_scroll: usize,
    /// What the tab has read of each agent's history, by run and agent index.
    pub(crate) agent_histories: HashMap<(String, usize), AgentHistory>,
    /// The open agent page's focused entry, what it expanded, and its last layout.
    pub(crate) agent_page: AgentPageState,
    /// The workflow cells runs named that the tab already refreshed the cell list for, so a run
    /// from a cell the session no longer lists does not refresh it again and again.
    pub(crate) requested_run_origins: HashSet<String>,
    /// The workflow runs should be listed again: the agent's workflow tool ran.
    pub(crate) workflows_stale: bool,
    /// When the workflow runs were last asked for.
    pub(crate) workflows_requested_at: Option<Instant>,
    /// The background shell processes should be listed again.
    pub(crate) processes_stale: bool,
    /// When the background shell processes were last asked for.
    pub(crate) processes_requested_at: Option<Instant>,
    /// The team sessions should be listed again.
    pub(crate) team_stale: bool,
    /// When the team sessions were last asked for.
    pub(crate) team_requested_at: Option<Instant>,
    /// What the tab has read of each team session's conversation, by session ID.
    pub(crate) team_histories: HashMap<String, TeamHistoryRead>,
    /// The agents whose conversation the sidebar shows inline under them, by run and index.
    pub(crate) sidebar_previews: HashSet<(String, usize)>,
    /// The team the session joined; `None` while it is in none, when the sidebar shows no team.
    pub(crate) team_name: Option<String>,
    /// The ID this session is a team member under, which the board's owners are named by.
    pub(crate) team_member: Option<String>,
    /// The team's other members: this session is not among them.
    pub(crate) team_sessions: Vec<TeamSession>,
    pub(crate) team_tasks: Vec<TeamTask>,
    pub(crate) show_team: bool,
    pub(crate) team_scroll_from_bottom: usize,
    pub(crate) tree_label_edit: Option<TreeLabelEditor>,
    pub(crate) pending_branch: Option<(SessionId, BranchPoint)>,
    pub(crate) rename_prefill: bool,
    pub(crate) reload_status_pending: Option<String>,
    pub(crate) steering_mode: QueueMode,
    pub(crate) follow_up_mode: QueueMode,
    /// Preferred provider transport from settings; the settings row cycles it.
    pub(crate) preferred_transport: PreferredTransport,
    /// Install telemetry from settings; the settings row toggles it.
    pub(crate) install_telemetry: bool,
    /// The HTTP header or body idle timeout from settings; the settings row cycles it.
    pub(crate) http_idle_timeout_ms: u64,
    pub(crate) queue_modes_initialized: bool,
    pub(crate) workspace_root: Option<PathBuf>,
    /// Live connected participants in a shared remote session.
    pub(crate) participants: Vec<vanora_core::protocol::SessionParticipant>,
    pub(crate) bash_running: bool,
}

#[cfg(test)]
impl App {
    /// A model picker whose rows match `query` and this app's model scope, for tests that seed
    /// the picker directly instead of opening it.
    pub(crate) fn model_picker_with(
        &self,
        items: Vec<PromptAutocompleteItem>,
        query: LineEditor,
        selected: usize,
    ) -> ModelPicker {
        ModelPicker::new(
            items,
            query,
            selected,
            self.model_picker_scope,
            &self.scoped_models,
            self.current_model_value.as_deref(),
            self.default_model_value.as_deref(),
        )
    }
}

impl App {
    pub(crate) fn new(
        provider_label: impl AsRef<str>,
        api_label: Option<String>,
        model: impl AsRef<str>,
        prompt: String,
        _session_id: Option<String>,
    ) -> Self {
        let prompt = normalize_prompt_newlines(prompt);
        let mut transcript = Transcript::default();
        let keymap = keymap::KeymapCell::default();
        let tui_preferences = preferences::current();
        transcript.image_previews_enabled =
            tui_preferences.show_images && !tui_preferences.block_images;
        transcript.image_width_cells = tui_preferences.image_width_cells as u32;
        Self {
            provider_label: sanitize_single_line(provider_label.as_ref()),
            api_label,
            model_label: sanitize_terminal_text(model.as_ref()),
            model_speed: None,
            session_name: None,
            session_name_pending: false,
            session_info_pending: false,
            sandbox_command_pending: false,
            model_switch_pending: false,
            model_switch_uncertain: false,
            needs_login: false,
            pending_login_model: None,
            signing_in: false,
            next_run_model: None,
            next_run_thinking: None,
            thinking_selection: ThinkingSelection::Unspecified,
            reasoning_deadline_ms: None,
            thinking_switch_pending: false,
            thinking_switch_uncertain: false,
            auto_compaction_enabled: true,
            compaction_trigger_percent: None,
            compaction_threshold_path: None,
            auto_retry_enabled: true,
            ultracode_enabled: false,
            retry_status: None,
            agent_setting_pending: None,
            agent_setting_sync_id: None,
            agent_setting_sync_owner: None,
            shared_agent_setting_pending: None,
            agent_setting_uncertain: HashSet::new(),
            manual_compaction_pending: false,
            manual_compaction_uncertain: false,
            automatic_compaction_active: false,
            program_outcome: ProgramOutcome::Idle,
            task_completion_notification_mode: tui_preferences.task_completion_notification_mode,
            notification_prompt: None,
            notification_assistant_text: None,
            notification_stop_reason: None,
            notification_error: None,
            pending_queue_inputs: Vec::new(),
            uncertain_queue_drafts: Vec::new(),
            queue_input_uncertain: false,
            keymap,
            show_thinking_blocks: !tui_preferences.hide_thinking_block,
            notice_cache_misses: tui_preferences.notice_cache_misses,
            notice_cache_warming: tui_preferences.notice_cache_warming,
            notice_compaction_costs: tui_preferences.notice_compaction_costs,
            notice_reasoning_drops: tui_preferences.notice_reasoning_drops,
            show_tips: tui_preferences.show_tips,
            tip_seed: next_tip_seed(),
            last_dropped_reasoning: None,
            last_turn_cache_read_tokens: None,
            editor_padding_x: tui_preferences.editor_padding_x,
            output_pad: tui_preferences.output_pad,
            autocomplete_max_visible: tui_preferences.autocomplete_max_visible,
            quiet_startup: tui_preferences.quiet_startup,
            double_escape_action: tui_preferences.double_escape_action,
            tree_filter_mode: tui_preferences.tree_filter_mode,
            enable_skill_commands: tui_preferences.enable_skill_commands,
            show_images: tui_preferences.show_images,
            image_width_cells: tui_preferences.image_width_cells,
            auto_resize_images: tui_preferences.auto_resize_images,
            remote_image_auto_resize_known: false,
            block_images: tui_preferences.block_images,
            show_hardware_cursor: tui_preferences.show_hardware_cursor,
            show_terminal_progress: tui_preferences.show_terminal_progress,
            scrollbar_mode: tui_preferences.fullscreen_scrollbar,
            copy_on_select: tui_preferences.fullscreen_copy_on_select,
            wheel_scroll_lines: tui_preferences.fullscreen_wheel_scroll_lines,
            wheel_accelerator: WheelScrollAccelerator::default(),
            startup_resources: Vec::new(),
            startup_context: None,
            toggled_thinking_runs: HashSet::new(),
            summary_cards_expanded: false,
            toggled_summary_cards: HashSet::new(),
            cursor: prompt.graphemes(true).count(),
            prompt_vertical_column: None,
            prompt_undo: Vec::new(),
            prompt_redo: Vec::new(),
            prompt_pastes: BTreeMap::new(),
            prompt_paste_counter: 0,
            last_prompt_edit_was_word: false,
            prompt_kill_ring: KillRing::default(),
            last_prompt_action: PromptAction::Other,
            prompt_yank_byte_range: None,
            prompt_jump: None,
            last_ctrl_c: None,
            last_escape: None,
            flash: None,
            prompt_history: VecDeque::new(),
            prompt_history_index: None,
            prompt_history_draft: None,
            prompt_autocomplete_request: None,
            prompt_autocomplete_request_id: 0,
            prompt_autocomplete_task: None,
            prompt_autocomplete_menu: None,
            pending_paste_autocomplete: false,
            model_autocomplete_items: Vec::new(),
            host_autocomplete_items: Arc::default(),
            thinking_autocomplete_items: Vec::new(),
            model_thinking_levels: BTreeMap::new(),
            prompt_resource_items: Vec::new(),
            command_catalog: Value::Null,
            current_model_value: None,
            default_model_value: None,
            last_assistant_text: None,
            last_routed_model: None,
            pending_images: Vec::new(),
            pending_image_previews: RefCell::default(),
            pending_image_source_bytes: 0,
            prompt,
            transcript,
            status: String::new(),
            clipboard_paste_focus: None,
            clipboard_focus_version: 0,
            feedback_focused: false,
            last_cache_hit_rate: None,
            token_speed: TokenSpeed::default(),
            plan_quota: None,
            plan_quota_window: None,
            plan_quota_fetch: None,
            context_window: None,
            context_percent: None,
            session_cost: 0.0,
            remote_queue_steering: Vec::new(),
            remote_queue_follow_up: Vec::new(),
            subscription_credential: false,
            anthropic_extra_usage_warning: true,
            anthropic_warning_shown: false,
            spinner_frame: 0,
            working_since: None,
            turns_since_message: 0,
            turn_open: false,
            painted_submitted_prompt: false,
            painted_submitted_prompt_text: None,
            user_message_open: false,
            streaming_thinking: BTreeMap::new(),
            streaming_text_content: None,
            closed_streaming_text: BTreeMap::new(),
            retry_stream_start_offset: None,
            assistant_needs_spacer: true,
            state: RunState::Editing,
            goal_state: GoalState::default(),
            plan_active: false,
            permission_preset: None,
            permission_settings: None,
            todo_state: TodoState::default(),
            plan_collapsed: false,
            show_todos: false,
            todos_scroll_from_bottom: 0,
            show_info_page: false,
            info_page_scroll_from_bottom: 0,
            session_page: None,
            goal_confirmation: None,
            goal_state_received: false,
            goal_editor: None,
            goal_edit_request: None,
            goal_creation_request: None,
            loading_goal_objective: None,
            goal_read_request: None,
            expanded_tool_details: HashSet::new(),
            all_tool_details_expanded: false,
            tool_detail_focus: None,
            reveal_focused_tool_detail: false,
            card_anchor: None,
            last_tool_cards: Vec::new(),
            card_selection: None,
            card_scrollbar_drag: None,
            card_autoscroll: None,
            pending_selection_copy: None,
            side_questions: Vec::new(),
            shown_side_question_id: None,
            side_question_picker: None,
            side_question_history_session: None,
            band_path_selection: None,
            compact_confirm: None,
            session_share_pending: false,
            bug_report_prompt: None,
            bug_report_pending: false,
            self_update_pending: false,
            available_update: None,
            mascot_epoch: Instant::now(),
            next_side_question_id: 0,
            scroll_from_bottom: 0,
            transcript_frozen_row: None,
            transcript_reading_source: None,
            transcript_rows: 10,
            transcript_selection: None,
            prompt_selection: None,
            transcript_autoscroll: None,
            transcript_last_click: None,
            search: None,
            history_search: None,
            pending_history_search: None,
            search_pending_refresh: false,
            search_match_press: None,
            pending_search_anchor: None,
            search_open: None,
            return_to_search: None,
            last_transcript_text: TranscriptText::default(),
            debug_log_pending: false,
            document_rows: 0,
            last_user_prompt_rows: Vec::new(),
            last_hyperlink_hits: Vec::new(),
            hyperlink_press: None,
            pending_preview_open: None,
            transcript_scrollbar_drag: false,
            transcript_scrollbar_grab: 0,
            transcript_scroll_activity: None,
            pointer: None,
            pending_interactions: VecDeque::new(),
            pending_remote_prompt: None,
            remote_turn_uncertain: false,
            history_changed_refresh: false,
            older_history_before: None,
            older_history_loading: false,
            older_history_failed: false,
            live_trim_in_flight: false,
            live_trim_text_threshold: view_state::LIVE_TRIM_TEXT_BYTES,
            live_trim_tools_threshold: view_state::LIVE_TRIM_TOOL_DETAILS,
            interaction_input: String::new(),
            interaction_cursor: 0,
            interaction_vertical_column: None,
            interaction_choice: 0,
            ask_form: AskForm::default(),
            stashed_ask_forms: Vec::new(),
            remote_access: None,
            local_core: false,
            remote_provider_auth: None,
            access_panel: None,
            model_picker: None,
            role_model_picker: None,
            model_picker_scope: ModelScope::All,
            model_catalog_refresh: None,
            next_model_catalog_refresh_id: 1,
            model_catalog_refresh_sink: None,
            tui_plugins: tui_plugins::TabPlugins::default(),
            theme_picker: None,
            permission_preset_picker: None,
            thinking_picker: None,
            model_thinking_picker: None,
            login: None,
            im_setup: None,
            mcp_picker: None,
            project_picker: None,
            host_picker: None,
            host_tasks: host_tasks::TaskUi::default(),
            session_picker: None,
            session_picker_request_id: 0,
            settings_picker: None,
            frame_margins_draft: None,
            compaction_threshold_draft: None,
            warnings_picker: None,
            trust_picker: None,
            plugin_panel: None,
            local_workspace_trust: None,
            scoped_models: Vec::new(),
            scoped_model_pins: Vec::new(),
            scoped_model_options: Vec::new(),
            scoped_models_editor: None,
            scoped_models_query: LineEditor::default(),
            durable_panel: None,
            pending_resume_session: None,
            branch_picker: None,
            checkpoint_picker: None,
            checkpoint_dialog: None,
            branch_summary_picker: None,
            branch_summary_editor: None,
            branch_summary_skip_prompt: false,
            subagent_runs: Vec::new(),
            workflow_runs: Vec::new(),
            background_processes: Vec::new(),
            workflow_launches: HashSet::new(),
            unread_subagent_runs: HashSet::new(),
            sidebar_dismissed: false,
            sidebar_forced: false,
            sidebar_focused: false,
            sidebar_selection: None,
            agent_tabs: Default::default(),
            agent_view: None,
            subagent_steer: None,
            stop_armed: None,
            sidebar_last_click: None,
            sidebar_scroll: 0,
            agent_histories: HashMap::new(),
            agent_page: AgentPageState::default(),
            requested_run_origins: HashSet::new(),
            workflows_stale: false,
            workflows_requested_at: None,
            processes_stale: false,
            processes_requested_at: None,
            // The session may be in a team already: it was open before, or
            // its agent joined one.
            team_stale: true,
            team_requested_at: None,
            team_histories: HashMap::new(),
            sidebar_preview_scroll_from_bottom: 0,
            sidebar_previews: HashSet::new(),
            team_name: None,
            team_member: None,
            team_sessions: Vec::new(),
            team_tasks: Vec::new(),
            show_team: false,
            team_scroll_from_bottom: 0,
            tree_label_edit: None,
            pending_branch: None,
            rename_prefill: false,
            reload_status_pending: None,
            steering_mode: QueueMode::OneAtATime,
            follow_up_mode: QueueMode::OneAtATime,
            preferred_transport: PreferredTransport::Auto,
            install_telemetry: true,
            http_idle_timeout_ms: DEFAULT_HTTP_IDLE_TIMEOUT_MS,
            queue_modes_initialized: false,
            workspace_root: None,
            participants: Vec::new(),
            bash_running: false,
        }
    }

    pub(crate) fn can_save_model_scope(&self) -> bool {
        self.remote_access
            .as_ref()
            .is_none_or(|access| access.session_id().is_none())
    }

    pub(crate) fn is_view_only(&self) -> bool {
        self.remote_access
            .as_ref()
            .is_some_and(RemoteAccess::is_view_only)
    }

    /// Whether the conversation runs on another host's Core, which owns its settings and
    /// sign-ins, rather than on this machine's.
    pub(crate) fn on_remote_host(&self) -> bool {
        self.remote_access.is_some() && !self.local_core
    }

    pub(crate) fn is_message_only(&self) -> bool {
        self.remote_access
            .as_ref()
            .is_some_and(RemoteAccess::is_message_only)
    }

    pub(crate) fn can_control_session(&self) -> bool {
        self.remote_access
            .as_ref()
            .is_none_or(RemoteAccess::can_control_session)
    }

    pub(crate) fn is_session_owner(&self) -> bool {
        self.remote_access
            .as_ref()
            .is_none_or(RemoteAccess::is_owner)
    }

    pub(crate) fn local_participant_id(&self) -> Option<String> {
        self.remote_access
            .as_ref()
            .map(RemoteAccess::participant_id)
    }

    pub(crate) fn is_multi_user(&self) -> bool {
        self.participants.len() > 1 || self.is_message_only()
    }

    /// Whether this peer is permitted to resolve `kind`.
    pub(crate) fn can_answer_interaction(&self, kind: &InteractionKind) -> bool {
        match kind {
            InteractionKind::Permission { .. } => {
                if kind.is_owner_only() {
                    self.is_session_owner()
                } else {
                    self.can_control_session()
                }
            }
            InteractionKind::PlanApproval { .. } => {
                if self.is_multi_user() {
                    self.is_session_owner()
                } else {
                    self.can_control_session()
                }
            }
            InteractionKind::HostCoordination { .. } => self.is_session_owner(),
            InteractionKind::Question { target, .. } => {
                if self.is_view_only() {
                    return false;
                }
                match target {
                    Some(target) if !target.is_any() => {
                        self.is_session_owner()
                            || self.local_participant_id().as_deref()
                                == Some(target.participant_id.as_str())
                    }
                    _ => true,
                }
            }
        }
    }

    pub(crate) fn sync_image_preview_settings(&mut self) {
        let enabled = self.show_images && !self.block_images;
        if !enabled && self.transcript.image_previews_enabled {
            self.transcript.clear_image_previews();
        }
        self.transcript.image_previews_enabled = enabled;
        self.transcript.image_width_cells = self.image_width_cells as u32;
    }

    pub(crate) fn goal_input_owned(&self) -> bool {
        self.goal_editor.is_some()
            || self.loading_goal_objective.is_some()
            || self.goal_creation_request.is_some()
    }

    /// Whether a modal overlay owns the transcript rows, so mouse drag selection stays off.
    pub(crate) fn transcript_overlay_blocks_selection(&self) -> bool {
        self.login.is_some()
            || self.im_setup.is_some()
            || self.mcp_picker.is_some()
            || self.host_picker.is_some()
            || self.host_tasks.is_open()
            || self.model_picker.is_some()
            || self.role_model_picker.is_some()
            || self.theme_picker.is_some()
            || self.permission_preset_picker.is_some()
            || self.thinking_picker.is_some()
            || self.model_thinking_picker.is_some()
            || self.session_picker.is_some()
            || self.settings_picker.is_some()
            || self.warnings_picker.is_some()
            || self.trust_picker.is_some()
            || self.side_question_picker.is_some()
            || self.goal_input_owned()
            || self.goal_confirmation.is_some()
            || self.compact_confirm.is_some()
            || self.bug_report_prompt.is_some()
            || self.scoped_models_editor.is_some()
            || self.branch_picker.is_some()
            || self.checkpoint_picker.is_some()
            || self.checkpoint_dialog.is_some()
    }

    pub(crate) fn signed_out_status(&self) -> &'static str {
        if self.remote_access.is_some() && self.remote_provider_auth.is_none() {
            "No model selected · ask the Core host owner to sign in"
        } else {
            SIGNED_OUT_STATUS
        }
    }

    /// Put a tab whose session runs on the signed-out placeholder model into the signed-out
    /// state. The main loop switches to an available model if one was found, or opens the
    /// login panel to let the user configure a provider.
    pub(crate) fn enter_signed_out(&mut self, login_model: Option<String>) {
        self.needs_login = true;
        self.model_label = SIGNED_OUT_MODEL_LABEL.to_owned();
        self.model_speed = None;
        self.current_model_value = None;
        self.thinking_autocomplete_items = prompt_model_thinking_items(false, None, false);
        self.status = self.signed_out_status().to_owned();
        // Sign-in happens on the Core, which only a client with host access can reach.
        if self.remote_provider_auth.is_none() {
            return;
        }
        match login_model {
            Some(model) => self.pending_login_model = Some(model),
            None if self.login.is_none() => login::open(self),
            None => {}
        }
    }

    pub(crate) fn update_model_info(&mut self, model_info: &serde_json::Value) {
        let provider = model_info
            .get("provider")
            .and_then(serde_json::Value::as_str);
        let model = model_info.get("id").and_then(serde_json::Value::as_str);
        if let Some((provider, model)) = provider.zip(model) {
            if vanora_core::runtime::is_signed_out_model(provider, model) {
                if !self.needs_login {
                    let available = self
                        .model_autocomplete_items
                        .first()
                        .map(|item| item.value.clone());
                    self.enter_signed_out(available);
                }
                return;
            }
            self.needs_login = false;
            self.pending_login_model = None;
        }
        self.model_speed = match model_info
            .get("modelSpeed")
            .and_then(serde_json::Value::as_str)
        {
            Some("standard") => Some(ModelSpeed::Standard),
            Some("fast") => Some(ModelSpeed::Fast),
            _ => None,
        };
        let thinking_level_map = model_info.get("thinkingLevelMap").and_then(|value| {
            serde_json::from_value::<BTreeMap<String, Option<String>>>(value.clone()).ok()
        });
        self.thinking_autocomplete_items = prompt_model_thinking_items(
            model_info
                .get("reasoning")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            thinking_level_map.as_ref(),
            model_info["supportsPersistent"] == true,
        );
        if let (Some(provider), Some(model)) = (provider, model) {
            // A plan quota belongs to the provider's account; another provider's says nothing
            // about this one, so the band shows the cost until the new provider reports its own.
            let previous_provider = self
                .current_model_value
                .as_deref()
                .and_then(|value| value.split_once('/'))
                .map(|(provider, _)| provider);
            if previous_provider != Some(provider) {
                self.plan_quota = None;
                self.plan_quota_window = None;
                self.plan_quota_fetch = None;
            }
            let identity = format!("{provider}/{model}");
            if self.current_model_value.as_ref() != Some(&identity) {
                self.reasoning_deadline_ms = None;
            }
            self.current_model_value = Some(identity);
            let name = model_info.get("name").and_then(serde_json::Value::as_str);
            let item = prompt_model_autocomplete_item(provider, model, name);
            if !self
                .model_autocomplete_items
                .iter()
                .any(|candidate| candidate.value == item.value)
            {
                self.model_autocomplete_items.push(item);
            }
            // The new current model leads the empty-query rows and carries the `✓`, so an open
            // picker rebuilds its filtered list without waiting for a keystroke.
            let selected = self.selected_model_picker_value();
            if let Some(picker) = self.model_picker.as_mut() {
                picker.refilter(
                    self.model_picker_scope,
                    &self.scoped_models,
                    self.current_model_value.as_deref(),
                    self.default_model_value.as_deref(),
                );
                if let Some(position) = selected
                    .as_deref()
                    .and_then(|value| picker.filtered_position(value))
                {
                    picker.selected = position;
                }
            }
        }
        if !self.on_remote_host()
            && let Some(provider) = provider
        {
            self.provider_label = sanitize_single_line(provider);
        }
        if let Some(model) = model {
            let model_label = if self.on_remote_host() {
                match provider {
                    Some(provider) => format!("{provider}/{model}"),
                    None => model.to_owned(),
                }
            } else {
                model.to_owned()
            };
            self.model_label = sanitize_terminal_text(&model_label);
        }
        self.api_label = model_info
            .get("api")
            .and_then(serde_json::Value::as_str)
            .map(sanitize_single_line);
        self.subscription_credential = model_info
            .get("credentialType")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|kind| kind == "oauth");
        if provider == Some("anthropic")
            && self.subscription_credential
            && self.anthropic_extra_usage_warning
            && !self.anthropic_warning_shown
        {
            self.anthropic_warning_shown = true;
            self.transcript.push_str(&format!(
                "\n[warning] {ANTHROPIC_SUBSCRIPTION_AUTH_WARNING}\n"
            ));
            self.follow_stream_output();
        }
        self.context_window = model_info
            .get("contextWindow")
            .and_then(serde_json::Value::as_u64);
    }

    pub(crate) fn update_thinking_selection(&mut self, selection: ThinkingSelection) {
        if selection != self.thinking_selection {
            self.reasoning_deadline_ms = None;
        }
        self.thinking_selection = selection;
        self.thinking_switch_uncertain = false;
    }

    pub(crate) fn update_agent_settings(
        &mut self,
        auto_compaction_enabled: bool,
        auto_retry_enabled: bool,
        ultracode_enabled: bool,
    ) {
        self.auto_compaction_enabled = auto_compaction_enabled;
        self.auto_retry_enabled = auto_retry_enabled;
        self.ultracode_enabled = ultracode_enabled;
    }

    pub(crate) fn apply_agent_settings_info(
        &mut self,
        auto_compaction_enabled: bool,
        auto_retry_enabled: bool,
        ultracode_enabled: bool,
        refresh_sync_id: Option<u64>,
    ) {
        if let Some(sync_id) = refresh_sync_id {
            let matches_pending_sync = self.agent_setting_pending.is_some_and(|setting| {
                self.agent_setting_sync_id == Some(sync_id)
                    && self.agent_setting_uncertain.contains(&setting)
            }) || self
                .shared_agent_setting_pending
                .is_some_and(|pending| pending.uncertain && pending.sync_id == sync_id);
            if !matches_pending_sync {
                return;
            }
        }
        let reconciles_pending_setting = refresh_sync_id.is_some_and(|sync_id| {
            self.agent_setting_pending.is_some_and(|setting| {
                self.agent_setting_sync_id == Some(sync_id)
                    && self.agent_setting_uncertain.contains(&setting)
            })
        });
        let reconciles_shared_setting = refresh_sync_id.is_some_and(|sync_id| {
            self.shared_agent_setting_pending
                .is_some_and(|pending| pending.uncertain && pending.sync_id == sync_id)
        });
        self.update_agent_settings(
            auto_compaction_enabled,
            auto_retry_enabled,
            ultracode_enabled,
        );
        if reconciles_pending_setting {
            if let Some(setting) = self.agent_setting_pending {
                self.agent_setting_uncertain.remove(&setting);
            }
            self.agent_setting_pending = None;
            self.agent_setting_sync_id = None;
            self.agent_setting_sync_owner = None;
        }
        if reconciles_shared_setting {
            self.shared_agent_setting_pending = None;
        }
        if reconciles_pending_setting || reconciles_shared_setting {
            self.status = format!(
                "Remote settings refreshed · automatic compaction {} · automatic retry {} · Ultracode {}",
                if auto_compaction_enabled { "on" } else { "off" },
                if auto_retry_enabled { "on" } else { "off" },
                if ultracode_enabled { "on" } else { "off" }
            );
        }
    }

    pub(crate) fn mark_agent_settings_refresh_failed(&mut self, sync_id: u64) {
        let matches_pending_sync = self.agent_setting_pending.is_some_and(|setting| {
            self.agent_setting_sync_id == Some(sync_id)
                && self.agent_setting_uncertain.contains(&setting)
        }) || self
            .shared_agent_setting_pending
            .is_some_and(|pending| pending.uncertain && pending.sync_id == sync_id);
        if matches_pending_sync {
            self.status = "Remote settings refresh failed · reconnect to reconcile".to_owned();
        }
    }

    pub(crate) fn update_agent_setting(&mut self, setting: AutoAgentSetting, enabled: bool) {
        match setting {
            AutoAgentSetting::Compaction => self.auto_compaction_enabled = enabled,
            AutoAgentSetting::Retry => self.auto_retry_enabled = enabled,
            AutoAgentSetting::Ultracode => self.ultracode_enabled = enabled,
        }
        self.agent_setting_uncertain.remove(&setting);
    }

    pub(crate) fn has_pending_session_operation(&self) -> bool {
        self.has_prompt_blocking_session_operation() || self.manual_compaction_pending
    }

    pub(crate) fn has_prompt_blocking_session_operation(&self) -> bool {
        self.session_name_pending
            || self.model_switch_pending
            || self.thinking_switch_pending
            || self.agent_setting_pending.is_some()
    }

    /// What the terminal reports for this tab: a blocking dialog
    /// wins, then an active run or compaction, then the last run's outcome.
    /// A connecting tab has no run yet, so it reports that outcome, and an
    /// unavailable session reports an error. Prompts and assistant output are
    /// never reported.
    pub(crate) fn program_status(&self) -> ProgramStatus {
        let interaction = self.current_interaction();
        if let Some(request) = interaction.filter(|request| !request.is_deferred()) {
            return match request.kind() {
                InteractionKind::Permission { tool_name, .. } => ProgramStatus::blocked(
                    BlockedKind::Permission,
                    Some(&format!("Permission required: {tool_name}")),
                ),
                InteractionKind::Question { question, .. } => {
                    ProgramStatus::blocked(BlockedKind::Question, Some(question))
                }
                InteractionKind::PlanApproval { .. } => ProgramStatus::blocked(
                    BlockedKind::Permission,
                    Some("Approve the proposed plan"),
                ),
                InteractionKind::HostCoordination { .. } => {
                    ProgramStatus::blocked(BlockedKind::Permission, Some("Review the Host task"))
                }
            };
        }
        if let Some(status) = crate::login::blocked_status(self) {
            return status;
        }
        if let Some(status) = crate::tui_plugins::blocked_status(self) {
            return status;
        }
        if self.manual_compaction_pending {
            return ProgramStatus::working(Some("Compacting context"));
        }
        if matches!(
            self.state,
            RunState::Running | RunState::Cancelling | RunState::Uncertain
        ) || (self.state == RunState::AwaitingInteraction
            && (interaction.is_none() || self.working_since.is_some()))
        {
            return ProgramStatus::working(self.session_name.as_deref());
        }
        if self.state == RunState::Unavailable {
            return ProgramStatus::error(self.program_outcome.error_message());
        }
        self.program_outcome.status(self.session_name.as_deref())
    }

    /// Whether a run or a manual compaction is in progress, which is when the
    /// terminal's progress indicator stays active.
    pub(crate) fn terminal_progress_active(&self) -> bool {
        self.manual_compaction_pending
            || self.state == RunState::Running
            || (self.working_since.is_some()
                && self
                    .current_interaction()
                    .is_some_and(UiInteractionRequest::is_deferred))
    }

    pub(crate) fn pending_remote_agent_setting(&self) -> Option<SharedAgentSettingPending> {
        self.shared_agent_setting_pending.or_else(|| {
            let setting = self.agent_setting_pending?;
            Some(SharedAgentSettingPending {
                sync_id: self.agent_setting_sync_id?,
                setting,
                owner_tab_id: self.agent_setting_sync_owner?,
                uncertain: self.agent_setting_uncertain.contains(&setting),
            })
        })
    }

    fn with_uncertain_session_status(&self, mut status: String) -> String {
        if self.model_switch_uncertain {
            status.push_str(" · last model switch result is uncertain");
        }
        if self.thinking_switch_uncertain {
            status.push_str(" · last thinking level change is uncertain");
        }
        for setting in &self.agent_setting_uncertain {
            status.push_str(&format!(" · last {} change is uncertain", setting.label()));
        }
        if self.manual_compaction_uncertain {
            status.push_str(" · last manual compaction result is uncertain");
        }
        if self.queue_input_uncertain {
            status.push_str(" · last queued input result is uncertain");
        }
        status
    }
}

#[cfg(test)]
fn next_tip_seed() -> usize {
    0
}

#[cfg(not(test))]
fn next_tip_seed() -> usize {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    // Start each process at a wall-clock offset so fresh sessions do not repeat tip 0.
    static NEXT_TIP_SEED: OnceLock<AtomicUsize> = OnceLock::new();
    let counter = NEXT_TIP_SEED.get_or_init(|| {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos() as usize;
        AtomicUsize::new(nanos)
    });
    counter.fetch_add(1, Ordering::Relaxed)
}
