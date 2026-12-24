//! A conversation on screen: what its frame paints over the transcript window, what that frame
//! hands back, what each mouse gesture does to it, and what runs on its own between events.
//!
//! The frame loop drives a tab's conversation through these functions, kept apart from the tab
//! strip, the prompt and the pickers around it, so whatever shows a conversation gets the same
//! cards, scrollbar, selection and search clicks.

use super::*;

/// The offsets of the scrollable conversation views, including the agent and team pages.
#[derive(Default, PartialEq, Eq)]
pub(crate) struct PaintedScroll([usize; 5]);

impl PaintedScroll {
    pub(crate) fn capture(app: &App) -> Self {
        Self(
            [
                TranscriptScroll::Transcript,
                TranscriptScroll::Todos,
                TranscriptScroll::InfoPage,
                TranscriptScroll::Preview,
                TranscriptScroll::Team,
            ]
            .map(|scroll| scroll.offset(app)),
        )
    }
}

/// Paints what sits over a conversation's transcript window, the jump-to-latest label and the open
/// search's box, and gathers everything the frame reports back about the conversation.
///
/// `hits` is what painting the window reported, `output_padding` and `output_width` the window's
/// margin and text width, `column_width` the transcript column's (the frame's, less the agents
/// sidebar while it shows), and `painted_rows` the rows the window had.
#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_frame(
    frame: &mut Frame,
    app: &App,
    hits: TranscriptHitRows,
    output_padding: usize,
    output_width: usize,
    column_width: usize,
    painted_rows: usize,
    pointer_offset: (u16, u16),
) -> DrawnRows {
    let jump_to_latest = hits.jump_to_latest_row.and_then(|row| {
        paint_jump_to_latest(frame, app, row, output_padding, output_width, column_width)
    });
    let search_buttons = app
        .search
        .as_ref()
        .map_or_else(SearchButtonHits::default, |search| {
            paint_search_box(frame, app, search, column_width, pointer_offset)
        });
    DrawnRows {
        tool_details: hits.tool_details,
        thinking_runs: hits.thinking_runs,
        summary_cards: hits.summary_cards,
        images: hits.images,
        transcript: hits.transcript,
        hyperlinks: hits.hyperlinks,
        jump_to_latest,
        search_buttons,
        painted_rows,
        document_rows: hits.document_rows,
        transcript_text: hits.transcript_text,
        user_prompt_rows: hits.user_prompts,
        selection_expired: hits.selection_expired,
        revealed_scroll: hits.revealed_scroll,
        tool_cards: hits.tool_cards,
        anchor_row: hits.anchor_row,
        ..DrawnRows::default()
    }
}

/// Takes back what the frame that painted `app`'s conversation reported: the window's geometry
/// for scrolling, where a card reveal settled, the cards and links a press can land on, and the
/// text an open search matches. Returns whether the search's matches changed, which the next frame
/// shows.
///
/// A reveal or a card toggled in place moves the window with the frame rather than by the reader,
/// so `painted` takes the offset it settled on and the `Auto` scrollbar stays hidden.
pub(crate) fn after_frame(
    app: &mut App,
    rows: &mut DrawnRows,
    painted: &mut PaintedScroll,
) -> bool {
    // Use the selection that the frame projected onto the current layout.
    if rows.selection_expired {
        app.transcript_selection = None;
        app.transcript_autoscroll = None;
    } else if let Some(mut selection) = rows.transcript.projected_selection {
        // Bring both ends to the same revision before the next drag can update one of them.
        for point in selection.source.iter_mut().flatten() {
            if let Some(range) = app
                .transcript
                .resolve_source(point.revision, point.start..point.end)
            {
                point.start = range.start;
                point.end = range.end;
                point.revision = app.transcript.source_revision();
            }
        }
        app.transcript_selection = Some(selection);
    }
    // The agent tab has its own viewport. Its shorter history must not clamp the session's
    // scroll position when the reader switches back.
    if rows.agent_page.is_none() {
        app.record_transcript_geometry(rows.document_rows, rows.painted_rows);
    }
    // A reveal of the focused tool card, or a card toggled in place, moved the window once; the
    // offset it settled on becomes the reader's, so the next scroll starts from there.
    if let Some(offset) = rows.revealed_scroll.take() {
        let top = rows.document_rows.saturating_sub(rows.painted_rows);
        app.scroll_from_bottom = offset.min(top);
        app.reveal_focused_tool_detail = false;
        app.freeze_while_away_from_bottom();
    }
    if rows.transcript.source_revision.is_some() {
        app.transcript_reading_source = rows.transcript.reading_source;
    }
    app.card_anchor = None;
    app.last_tool_cards = rows.tool_cards.clone();
    *painted = PaintedScroll::capture(app);
    // Replacing the rows truncates them when the document got shorter, so a search never matches
    // a row the last frame no longer drew. A frame that reused the last extraction leaves the rows
    // it reported in place.
    if let Some(text) = rows.transcript_text.take() {
        app.last_transcript_text = text;
    }
    let mut changed = false;
    if app.search.is_some() && app.search_pending_refresh {
        app.search_pending_refresh = false;
        input::refresh_transcript_search(app);
        changed = true;
    } else if input::refresh_transcript_search_document(app) {
        changed = true;
    }
    // Once the search has matched the laid-out text, a pending anchor moves it to the first match
    // at or after the anchor: the match a history search pick was found in.
    if let Some(row) = rows.anchor_row
        && app.pending_search_anchor.take().is_some()
    {
        let index = app.search.as_ref().and_then(|search| {
            search.matches.iter().position(|found| {
                found
                    .segments
                    .first()
                    .is_some_and(|segment| segment.row >= row)
            })
        });
        match index {
            Some(index) => input::select_transcript_search_match(app, index),
            None => input::center_transcript_row(app, row),
        }
        changed = true;
    }
    // A pending debug log still reads the text; its writer drops it afterwards.
    if app.search.is_none() && !app.debug_log_pending {
        app.last_transcript_text = TranscriptText::default();
    }
    app.last_user_prompt_rows = std::mem::take(&mut rows.user_prompt_rows);
    app.last_hyperlink_hits = std::mem::take(&mut rows.hyperlinks);
    changed
}

/// Ends every gesture a new press replaces: a selection in the transcript or in a card, a held
/// scrollbar, a drag's scrolling, and a press on a search match or hyperlink that has not been
/// released.
pub(crate) fn clear_gestures(app: &mut App) {
    app.transcript_selection = None;
    app.transcript_autoscroll = None;
    app.transcript_scrollbar_drag = false;
    app.transcript_scrollbar_grab = 0;
    app.card_selection = None;
    app.card_scrollbar_drag = None;
    app.card_autoscroll = None;
    app.search_match_press = None;
    app.hyperlink_press = None;
}

/// Steps the open search when a left press lands on one of the search box's navigation buttons,
/// and reports whether the press was a button's, so the transcript press starts no selection.
///
/// The frame that painted the box reported the cells, so a press that lands there steps the same
/// way the search's own keys do; a box the last frame painted and that has since closed leaves the
/// press to whatever replaced it.
pub(crate) fn search_button_press(
    app: &mut App,
    hits: &SearchButtonHits,
    mouse: MouseEvent,
) -> bool {
    let Some(button) = hits.at(mouse) else {
        return false;
    };
    if app.search.is_none() {
        return false;
    }
    step_transcript_search(app, button == SearchButton::Next);
    true
}

pub(crate) enum PressOutcome {
    Redraw,
    Unchanged,
}

/// Applies a left press on the conversation after [`clear_gestures`]. An agent page entry
/// opens on press, with the scrollbar column reserved for scrolling. A press on a hyperlink arms
/// it for release while still allowing the pointer to drag out a text selection.
pub(crate) fn press(
    app: &mut App,
    rows: &DrawnRows,
    mouse: MouseEvent,
    now: Instant,
) -> PressOutcome {
    let target = transcript_press(&rows.transcript, mouse);
    if jump_to_latest_press(app, rows.jump_to_latest, mouse) {
        // The label jumps back to the newest output, like pi's indicator: the press is the whole
        // gesture, so no text selection starts from it.
        return PressOutcome::Redraw;
    }
    if search_button_press(app, &rows.search_buttons, mouse) {
        // The press stepped the search, the way the search keys do; the box's rule is a click
        // target, so no text selection starts on it.
        return PressOutcome::Redraw;
    }
    if let Some(hit) = hit_at(&app.last_hyperlink_hits, mouse.row, mouse.column) {
        app.hyperlink_press = Some(PressedHyperlink {
            column: mouse.column,
            row: mouse.row,
            url: hit.url.clone(),
        });
    }
    if app.hyperlink_press.is_none()
        && app.agent_view.is_some()
        && !matches!(target, TranscriptPress::Scrollbar)
        && app.click_agent_page(mouse.row)
    {
        app.sidebar_focused = true;
        return PressOutcome::Redraw;
    }
    // Presses on a card: the scrollbar of an open viewport takes the thumb (a press on its track
    // jumps the thumb there first), the viewport's text starts a selection held in the card body's
    // own rows, and the body of a collapsed card that hides content opens it into a viewport.
    // Each gives the card the focus; a press anywhere else takes it away and leaves the viewport
    // open. A card's top border still expands it on release.
    let card = rows
        .tool_cards
        .iter()
        .find(|hit| hit.contains(mouse.row))
        .copied();
    let viewport = card.and_then(|hit| hit.viewport.map(|viewport| (hit.id, viewport)));
    if let Some((id, viewport)) = viewport
        && viewport.on_scrollbar(mouse.row, mouse.column)
    {
        app.focus_card_viewport(id);
        let window_row = viewport.window_row(mouse.row) as usize;
        let (thumb_start, thumb_rows) = viewport.geometry.thumb();
        let grab = if (thumb_start..thumb_start + thumb_rows).contains(&window_row) {
            window_row - thumb_start
        } else {
            let grab = thumb_rows / 2;
            app.set_card_viewport_start(
                id,
                viewport
                    .geometry
                    .start_for_thumb(window_row.saturating_sub(grab)),
            );
            grab
        };
        app.card_scrollbar_drag = Some((id, grab));
        return PressOutcome::Redraw;
    }
    if let Some((id, viewport)) = viewport
        && viewport.in_body(mouse.row)
    {
        app.focus_card_viewport(id);
        let start = app
            .card_viewport_start(id)
            .unwrap_or(viewport.geometry.start);
        let cell = (
            start + viewport.window_row(mouse.row) as usize,
            viewport.text_column_at(mouse.column),
        );
        app.card_selection = Some(CardSelection {
            id,
            anchor: cell,
            cursor: cell,
            dragged: false,
        });
        return PressOutcome::Redraw;
    }
    if app.hyperlink_press.is_none()
        && let Some(hit) = card
        && hit.scrollable
        && hit.viewport.is_none()
        && hit.title_row != Some(mouse.row)
    {
        // Opening the viewport moves the card's rows, so this press starts no selection.
        return if app.focus_card_viewport(hit.id) {
            PressOutcome::Redraw
        } else {
            PressOutcome::Unchanged
        };
    }
    let keeps_focus = card.is_some_and(|hit| app.transcript.focused_card == Some(hit.id));
    let mut changed = !keeps_focus && app.blur_card();
    match target {
        TranscriptPress::Scrollbar => {
            // The press grabbed the track: a drag scrolls the window from the grip it started
            // with, and no text selection starts from the scrollbar column.
            app.mark_transcript_scroll(now);
            changed |= begin_transcript_scrollbar_drag(app, &rows.transcript, mouse);
        }
        TranscriptPress::Selection(cell) => {
            let selection = transcript_press_selection(app, &rows.transcript, cell, now);
            app.transcript_selection = Some(selection);
            // A press inside a highlighted match makes it the current match on release, unless
            // the press becomes a drag.
            app.search_match_press = search_match_at(app, &rows.transcript, mouse);
        }
        TranscriptPress::Nothing => {}
    }
    if changed {
        PressOutcome::Redraw
    } else {
        PressOutcome::Unchanged
    }
}

/// Applies a left drag: a card's scrollbar or a selection in a card's text, the transcript's
/// scrollbar or its selection, which keeps scrolling while the pointer is past the window's edge.
/// Returns whether the drag changed what the frame paints.
pub(crate) fn drag(app: &mut App, rows: &DrawnRows, mouse: MouseEvent, now: Instant) -> bool {
    if app
        .hyperlink_press
        .as_ref()
        .is_some_and(|pressed| (pressed.column, pressed.row) != (mouse.column, mouse.row))
    {
        app.hyperlink_press = None;
    }
    let mut changed = card_mouse_drag(app, mouse, now);
    // A held track stays visible while the pointer holds it, even when the drag repeats the row it
    // already reached.
    if app.transcript_scrollbar_drag {
        app.mark_transcript_scroll(now);
    }
    changed |= apply_transcript_mouse_drag(app, &rows.transcript, mouse);
    update_transcript_autoscroll(app, &rows.transcript, mouse, now);
    changed
}

/// Ends a left gesture and returns the text copy-on-select copies, with the status the copy shows.
///
/// The release ends a scrollbar drag. A selection a drag made stays highlighted; a click without a
/// drag activates a pressed hyperlink, makes a pressed search match current, or toggles the card,
/// thinking run or summary under it.
pub(crate) fn release(
    app: &mut App,
    rows: &DrawnRows,
    now: Instant,
) -> Option<(String, &'static str)> {
    release_with_opener(app, rows, now, open_url)
}

pub(crate) fn release_with_opener(
    app: &mut App,
    rows: &DrawnRows,
    now: Instant,
    opener: impl FnOnce(&str) -> Result<(), String>,
) -> Option<(String, &'static str)> {
    // The track lingers for the hide delay after the drag, the way pi keeps it for a second after
    // a scroll.
    if app.transcript_scrollbar_drag {
        app.mark_transcript_scroll(now);
    }
    app.transcript_scrollbar_drag = false;
    app.transcript_scrollbar_grab = 0;
    let dragged = app
        .transcript_selection
        .is_some_and(|selection| selection.dragged)
        || app
            .card_selection
            .is_some_and(|selection| selection.dragged);
    if !dragged && let Some(pressed) = app.hyperlink_press.take() {
        app.transcript_selection = None;
        app.transcript_autoscroll = None;
        app.card_selection = None;
        app.card_autoscroll = None;
        app.card_scrollbar_drag = None;
        app.search_match_press = None;
        activate_hyperlink_with(app, &pressed.url, opener);
        return None;
    }
    app.hyperlink_press = None;
    let card_copy = apply_card_release(app).map(|text| (text, "Copying card selection…"));
    let transcript_copy = apply_transcript_release(
        app,
        &rows.transcript,
        &rows.tool_details,
        &rows.thinking_runs,
        &rows.summary_cards,
    )
    .map(|text| (text, "Copying transcript selection…"));
    card_copy.or(transcript_copy)
}

fn activate_hyperlink_with(
    app: &mut App,
    url: &str,
    opener: impl FnOnce(&str) -> Result<(), String>,
) {
    if let Some(id) = url.strip_prefix(crate::html_preview::LINK_PREFIX) {
        app.pending_preview_open = Some(id.to_owned());
        return;
    }
    if app.transcript.export_links.contains(url) {
        if let Err(error) = crate::hyperlinks::open_export_url(url) {
            app.status = error;
        }
        return;
    }
    if !crate::hyperlinks::can_open_target_locally(url)
        && crate::hyperlinks::openable_url(url).is_some()
    {
        let (label, target) = crate::hyperlinks::clipboard_fallback_for_url(url);
        let (status, delivery) =
            crate::commands::copy_text_to_clipboard_with_delivery(label, &target);
        app.report_clipboard_copy(
            format!("{status} · Hold Shift while clicking to open in terminal"),
            delivery,
        );
        if delivery != crate::commands::ClipboardCopyDelivery::Failed {
            crate::login::record_copied_url_from_click(app);
        }
        return;
    }
    if let Err(error) = opener(url) {
        app.status = error;
    }
}

/// The selection a right click or an explicit copy copies, with the status the copy shows.
///
/// The copy supersedes one still queued by the release, and every selection's highlight goes with it.
pub(crate) fn take_selection_copy(
    app: &mut App,
    rows: &DrawnRows,
) -> Option<(String, &'static str)> {
    let selected = match selection_copy_action(app) {
        Some(Action::CopyPromptSelection) => app
            .selected_prompt_text()
            .map(|text| (text, "Copying prompt selection…")),
        Some(Action::CopyCardSelection) => app
            .selected_card_text()
            .map(|text| (text, "Copying card selection…")),
        Some(Action::CopyPathSelection) => app
            .band_path_selection
            .clone()
            .map(|path| (path, "Copying path…")),
        Some(_) => app
            .transcript_selection
            .and_then(|selection| rows.transcript.selected_text(&selection))
            .map(|text| (text, "Copying transcript selection…")),
        None => None,
    }
    .filter(|(text, _)| !text.trim().is_empty())?;
    app.pending_selection_copy = None;
    app.transcript_selection = None;
    app.transcript_autoscroll = None;
    app.prompt_selection = None;
    app.card_selection = None;
    app.band_path_selection = None;
    Some(selected)
}

/// The direction a wheel event scrolls: `-1` toward the start of the document, `1` toward its end.
pub(crate) fn wheel_direction(mouse: MouseEvent) -> Option<i8> {
    match mouse.kind {
        MouseEventKind::ScrollUp => Some(-1),
        MouseEventKind::ScrollDown => Some(1),
        _ => None,
    }
}

/// Scrolls the focused card when the wheel is over it. Returns `None` when the wheel is elsewhere,
/// and whether the card moved otherwise.
pub(crate) fn card_wheel(app: &mut App, rows: &DrawnRows, mouse: MouseEvent) -> Option<bool> {
    let direction = wheel_direction(mouse)?;
    let over_card = app
        .transcript
        .focused_card
        .and_then(|id| rows.tool_cards.iter().find(|hit| hit.id == id))
        .is_some_and(|hit| hit.viewport.is_some() && hit.contains(mouse.row));
    over_card.then(|| app.scroll_card_viewport(direction))
}

/// Scrolls the conversation one wheel notch; Alt scrolls five times as far.
pub(crate) fn transcript_wheel(app: &mut App, mouse: MouseEvent) {
    if let Some(direction) = wheel_direction(mouse) {
        app.scroll_with_wheel(direction, mouse.modifiers.contains(KeyModifiers::ALT));
    }
}

/// Moves what runs on its own while a drag is held still: a selection held past the transcript's
/// or a card's edge keeps scrolling. Returns whether the frame changed.
pub(crate) fn tick(app: &mut App, rows: &DrawnRows, now: Instant) -> bool {
    // The loop's idle tick is the timer, so no busy loop is needed.
    let scrolled = advance_transcript_autoscroll(app, &rows.transcript, rows.document_rows, now);
    advance_card_autoscroll(app, now) | scrolled
}

/// Shows the `Auto` scrollbar once the reader has scrolled since the last frame, and hides it when
/// the delay after the last scroll runs out. Returns whether the frame changed.
pub(crate) fn track_scroll(app: &mut App, painted: &mut PaintedScroll, now: Instant) -> bool {
    let scroll = PaintedScroll::capture(app);
    let mut changed = false;
    if scroll != *painted {
        *painted = scroll;
        app.mark_transcript_scroll(now);
        changed = true;
    }
    app.expire_transcript_scroll_activity(now) | changed
}

/// Shows or hides every thinking block, and says which key turns them back.
pub(crate) fn toggle_thinking_blocks(app: &mut App) {
    app.show_thinking_blocks = !app.show_thinking_blocks;
    app.toggled_thinking_runs.clear();
    let key = app.keymap.current().display_keys(keymap::THINKING_TOGGLE);
    app.status = if app.show_thinking_blocks {
        format!("Thinking blocks shown · {key} to hide")
    } else {
        format!("Thinking blocks hidden · {key} to show")
    };
}
