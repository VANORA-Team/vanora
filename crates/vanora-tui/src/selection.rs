use super::*;

/// A copy-on-select copy queued by the release that made its selection. Pi copies on release, so
/// the event loop takes this queue in the same iteration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PendingSelectionCopy {
    pub(crate) text: String,
    pub(crate) status: &'static str,
    pub(crate) due: Instant,
}

/// Queues the copy of `text`, selected by a release at `now`. The event loop takes it in the
/// same iteration, matching Pi's copy-on-release behavior.
pub(crate) fn schedule_selection_copy(
    app: &mut App,
    text: String,
    status: &'static str,
    now: Instant,
) {
    app.pending_selection_copy = Some(PendingSelectionCopy {
        text,
        status,
        due: now,
    });
}

/// The queued copy, which is due as soon as it is scheduled.
pub(crate) fn take_due_selection_copy(app: &mut App, now: Instant) -> Option<PendingSelectionCopy> {
    app.pending_selection_copy
        .as_ref()
        .is_some_and(|copy| copy.due <= now)
        .then(|| app.pending_selection_copy.take())
        .flatten()
}

pub(crate) fn is_transcript_word_joiner(grapheme: &str) -> bool {
    grapheme
        .chars()
        .next()
        .is_some_and(|character| TRANSCRIPT_WORD_JOINERS.contains(&character))
        && grapheme.chars().nth(1).is_none()
}

/// The multi-click count of a left press on `cell` at `now`, recorded for the press that follows.
///
/// A press on the cell the last one landed on within [`TRANSCRIPT_MULTI_CLICK_INTERVAL`] advances
/// the count, wrapping from the third click back to a plain click so a fourth press toggles again;
/// a press anywhere else or after the interval starts over at one.
pub(crate) fn transcript_click_count(app: &mut App, cell: TranscriptCell, now: Instant) -> u8 {
    let count = match app.transcript_last_click {
        Some(previous)
            if previous.cell == cell
                && now.saturating_duration_since(previous.at)
                    <= TRANSCRIPT_MULTI_CLICK_INTERVAL =>
        {
            if previous.count >= 3 {
                1
            } else {
                previous.count + 1
            }
        }
        _ => 1,
    };
    app.transcript_last_click = Some(TranscriptClick {
        cell,
        at: now,
        count,
    });
    count
}

/// The selection a left press on `cell` starts: a double click selects the word under the cell and
/// a triple click its whole row, both with the drag flag already set so the release copies them
/// instead of toggling the tool or thinking row; a plain click starts the empty selection a drag
/// extends.
pub(crate) fn transcript_press_selection(
    app: &mut App,
    rows: &TranscriptRows,
    cell: TranscriptCell,
    now: Instant,
) -> TranscriptSelection {
    let range = match transcript_click_count(app, cell, now) {
        2 => rows.word_bounds(cell),
        3 => rows.line_bounds(cell.document_row),
        _ => None,
    };
    let (anchor, cursor, dragged) = match range {
        Some((start, end)) => (
            TranscriptCell {
                document_row: cell.document_row,
                column: start,
            },
            TranscriptCell {
                document_row: cell.document_row,
                column: end,
            },
            true,
        ),
        None => (cell, cell, false),
    };
    TranscriptSelection {
        anchor,
        cursor,
        dragged,
        source: [
            app.transcript.source_at(rows, anchor),
            app.transcript.source_at(rows, cursor),
        ],
    }
}

/// What a left press on the transcript starts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TranscriptPress {
    /// The press grabbed the scrollbar: a drag scrolls the window instead of selecting text.
    Scrollbar,
    /// The press starts a drag selection on this cell.
    Selection(TranscriptCell),
    /// The press landed on no selectable row.
    Nothing,
}

/// What a left press at `mouse` does, in the order the mouse handlers apply it: the scrollbar
/// column first, so a press there never starts a text selection.
pub(crate) fn transcript_press(rows: &TranscriptRows, mouse: MouseEvent) -> TranscriptPress {
    if let Some(scrollbar) = rows.scrollbar
        && mouse.column == scrollbar.column
        && scrollbar.contains(mouse.row)
    {
        return TranscriptPress::Scrollbar;
    }
    match rows.cell(mouse.row, mouse.column) {
        Some(cell) => TranscriptPress::Selection(cell),
        None => TranscriptPress::Nothing,
    }
}

/// The open search's match a left press at `mouse` landed inside, by its index among the matches.
///
/// The press counts only inside the columns the match is highlighted on: a press in the row's
/// left margin, which a selection clamps onto the first text column, lands in no match.
pub(crate) fn search_match_at(
    app: &App,
    rows: &TranscriptRows,
    mouse: MouseEvent,
) -> Option<usize> {
    let search = app.search.as_ref()?;
    let index = usize::from(mouse.row.checked_sub(rows.first_row)?);
    if index >= rows.rows.len() {
        return None;
    }
    let document_row = rows.first_line + index;
    // Matches carry document columns, which start after the row's left pad.
    let column = usize::from(mouse.column.checked_sub(rows.pad_for(document_row))?);
    let first = search.matches.partition_point(|found| {
        found
            .segments
            .last()
            .is_none_or(|segment| segment.row < document_row)
    });
    search.matches[first..]
        .iter()
        .take_while(|found| {
            found
                .segments
                .first()
                .is_some_and(|segment| segment.row <= document_row)
        })
        .position(|found| {
            found.segments.iter().any(|segment| {
                segment.row == document_row && (segment.start..segment.end).contains(&column)
            })
        })
        .map(|offset| first + offset)
}

/// Applies a left press on the jump-to-latest label and reports whether the label took it, so the
/// transcript press below it starts no drag selection.
pub(crate) fn jump_to_latest_press(
    app: &mut App,
    hit: Option<JumpToLatestHit>,
    mouse: MouseEvent,
) -> bool {
    if !hit.is_some_and(|hit| hit.contains(mouse)) {
        return false;
    }
    app.follow_output();
    true
}

/// Starts a scrollbar drag at a left press on the track and reports whether the press scrolled.
///
/// A press inside the thumb records where the thumb was held; a press on bare track grabs the
/// middle of the thumb and centres it under the pointer, the way pi jumps the bar on a track click.
pub(crate) fn begin_transcript_scrollbar_drag(
    app: &mut App,
    rows: &TranscriptRows,
    mouse: MouseEvent,
) -> bool {
    let Some(scrollbar) = rows.scrollbar else {
        return false;
    };
    let grab = scrollbar.grab_offset(mouse.row);
    // The press grabbed the track instead of starting a click sequence.
    app.transcript_last_click = None;
    app.transcript_scrollbar_drag = true;
    app.transcript_scrollbar_grab = grab;
    if scrollbar.thumb_contains(mouse.row) {
        return false;
    }
    let from_bottom = scrollbar.scroll_from_bottom_dragged(mouse.row, grab);
    if scrollbar.scroll.offset(app) == from_bottom {
        return false;
    }
    scrollbar.scroll.set_offset(app, from_bottom);
    true
}

/// Applies one left drag to the transcript and reports whether the painted frame changed.
///
/// A scrollbar drag scrolls the window its track belongs to; otherwise the drag extends the text
/// selection. A drag that repeats the track row or the selection cell the pointer already covers
/// leaves the frame as it is, so it must not repaint.
pub(crate) fn apply_transcript_mouse_drag(
    app: &mut App,
    rows: &TranscriptRows,
    mouse: MouseEvent,
) -> bool {
    if app.transcript_scrollbar_drag {
        let Some(scrollbar) = rows.scrollbar else {
            return false;
        };
        let from_bottom =
            scrollbar.scroll_from_bottom_dragged(mouse.row, app.transcript_scrollbar_grab);
        if scrollbar.scroll.offset(app) == from_bottom {
            return false;
        }
        scrollbar.scroll.set_offset(app, from_bottom);
        return true;
    }
    let Some(selection) = app.transcript_selection.as_mut() else {
        return false;
    };
    let Some(cell) = rows.drag_cell(selection, mouse) else {
        return false;
    };
    selection.cursor = cell;
    selection.source[1] = app.transcript.source_at(rows, cell);
    selection.dragged = true;
    // A drag ends the click sequence, so the release that follows cannot count as another click.
    app.transcript_last_click = None;
    true
}

/// Schedules the one-row scroll a drag keeps running while the pointer is past the transcript's
/// top or bottom edge, and stops it as soon as the pointer is back on the painted rows.
pub(crate) fn update_transcript_autoscroll(
    app: &mut App,
    rows: &TranscriptRows,
    mouse: MouseEvent,
    now: Instant,
) {
    let Some(selection) = app.transcript_selection else {
        app.transcript_autoscroll = None;
        return;
    };
    let Some(last_row) = rows.last_screen_row() else {
        app.transcript_autoscroll = None;
        return;
    };
    if !selection.dragged {
        app.transcript_autoscroll = None;
        return;
    }
    let direction = if mouse.row < rows.first_row {
        -1
    } else if mouse.row > last_row {
        1
    } else {
        0
    };
    if direction == 0 {
        app.transcript_autoscroll = None;
        return;
    }
    match &mut app.transcript_autoscroll {
        // The pointer kept its direction, so a horizontal move only changes the column the
        // selection edge follows without restarting the interval.
        Some(state) if state.direction == direction => state.column = mouse.column,
        _ => {
            app.transcript_autoscroll = Some(TranscriptAutoScroll {
                direction,
                column: mouse.column,
                at: now + TRANSCRIPT_AUTOSCROLL_INTERVAL,
            });
        }
    }
}

/// Scrolls the transcript one row and extends the selection to the new edge row when the drag's
/// auto-scroll interval has passed. Returns whether the frame changed.
///
/// The scroll stops at either end of the document instead of spinning on a window that cannot
/// move.
pub(crate) fn advance_transcript_autoscroll(
    app: &mut App,
    rows: &TranscriptRows,
    document_rows: usize,
    now: Instant,
) -> bool {
    let Some(state) = app.transcript_autoscroll else {
        return false;
    };
    if now < state.at {
        return false;
    }
    let Some(selection) = app.transcript_selection else {
        app.transcript_autoscroll = None;
        return false;
    };
    if rows.rows.is_empty() {
        app.transcript_autoscroll = None;
        return false;
    }
    let window = rows.rows.len();
    let max_scroll = document_rows.saturating_sub(window);
    let current = app.scroll_from_bottom.min(max_scroll);
    let next = if state.direction < 0 {
        (current + 1).min(max_scroll)
    } else {
        current.saturating_sub(1)
    };
    if next == current {
        app.transcript_autoscroll = None;
        return false;
    }
    app.set_transcript_scroll(next);
    let top = document_rows.saturating_sub(next).saturating_sub(window);
    let document_row = if state.direction < 0 {
        top
    } else {
        document_rows.saturating_sub(next).saturating_sub(1)
    };
    let column = rows.column(document_row, state.column);
    let cursor = TranscriptCell {
        document_row,
        column,
    };
    app.transcript_selection = Some(TranscriptSelection {
        cursor,
        source: [selection.source[0], app.transcript.source_at(rows, cursor)],
        dragged: true,
        ..selection
    });
    app.transcript_autoscroll = Some(TranscriptAutoScroll {
        at: now + TRANSCRIPT_AUTOSCROLL_INTERVAL,
        ..state
    });
    true
}

/// Applies one left release to the transcript and returns the text copy-on-select copies.
///
/// Pi keeps a drag selection highlighted after copying it, so the selection survives the release
/// and only a new press, the wheel, or a window change drops it. A release without a drag is a
/// click: a click that pressed inside a highlighted search match makes that match the current one
/// where it is on screen; any other click toggles the tool detail, thinking run, or summary card it
/// landed on. Either way it ends the selection.
pub(crate) fn apply_transcript_release(
    app: &mut App,
    rows: &TranscriptRows,
    tool_detail_rows: &[(u64, u16)],
    thinking_run_rows: &[(usize, u16)],
    summary_card_rows: &[(EntryId, u16)],
) -> Option<String> {
    app.transcript_autoscroll = None;
    let pressed_match = app.search_match_press.take();
    let selection = app.transcript_selection?;
    if selection.dragged {
        if !app.copy_on_select {
            return None;
        }
        return rows
            .selected_text(&selection)
            .filter(|text| !text.trim().is_empty());
    }
    app.transcript_selection = None;
    // The window stays where it is: the reader clicked a match they can already see.
    if let Some(index) = pressed_match
        && let Some(search) = app.search.as_mut()
        && index < search.matches.len()
    {
        search.current = index;
        return None;
    }
    let anchor_row = rows.screen_row(selection.anchor.document_row)?;
    if let Some((detail_id, _)) = tool_detail_rows.iter().find(|(_, row)| *row == anchor_row) {
        app.toggle_tool_detail_by_id(*detail_id);
    } else if let Some((run, _)) = thinking_run_rows.iter().find(|(_, row)| *row == anchor_row) {
        app.toggle_thinking_run(*run);
    } else if let Some((card, _)) = summary_card_rows.iter().find(|(_, row)| *row == anchor_row) {
        app.toggle_summary_card(*card);
    }
    None
}

/// Ends a card gesture and returns the selected text when copy-on-select is on.
pub(crate) fn apply_card_release(app: &mut App) -> Option<String> {
    app.card_scrollbar_drag = None;
    app.card_autoscroll = None;
    let selection = app.card_selection?;
    if !selection.dragged {
        app.card_selection = None;
        return None;
    }
    if !app.copy_on_select {
        return None;
    }
    app.selected_card_text()
        .filter(|text| !text.trim().is_empty())
}

/// Applies a left drag to a card and reports whether it changed anything.
///
/// A held scrollbar thumb follows the pointer, keeping the row it was grabbed by under it. A
/// selection started in a card's text extends to the cell under the pointer; while the pointer is
/// above or below the card's window the card scrolls, one row now and one per interval after
/// (see [`advance_card_autoscroll`]), and the selection's end follows the edge row into the text
/// the scroll reveals.
pub(crate) fn card_mouse_drag(app: &mut App, mouse: MouseEvent, now: Instant) -> bool {
    if let Some((id, grab)) = app.card_scrollbar_drag {
        let Some(viewport) = app.card_viewport_hit(id) else {
            return false;
        };
        let thumb_start = (viewport.window_row(mouse.row) - grab as isize).max(0) as usize;
        let start = viewport.geometry.start_for_thumb(thumb_start);
        return app.set_card_viewport_start(id, start);
    }
    let Some(selection) = app.card_selection else {
        return false;
    };
    let Some(viewport) = app.card_viewport_hit(selection.id) else {
        return false;
    };
    let window_row = viewport.window_row(mouse.row);
    let height = viewport.geometry.height.max(1) as isize;
    let direction: i8 = if window_row < 0 {
        -1
    } else if window_row >= height {
        1
    } else {
        0
    };
    let mut changed = false;
    if direction == 0 {
        app.card_autoscroll = None;
    } else if app
        .card_autoscroll
        .is_none_or(|(_, held, _)| held != direction)
    {
        changed |= app.scroll_card_viewport_by(selection.id, isize::from(direction));
        app.card_autoscroll = Some((selection.id, direction, now));
    }
    let start = app.card_viewport_start(selection.id).unwrap_or(0);
    let cursor = (
        start + window_row.clamp(0, height - 1) as usize,
        viewport.text_column_at(mouse.column),
    );
    if let Some(selection) = app.card_selection.as_mut()
        && (selection.cursor != cursor || !selection.dragged)
    {
        selection.dragged |= cursor != selection.anchor;
        selection.cursor = cursor;
        changed = true;
    }
    changed
}

/// Scrolls the card a held selection drag points past, one row per interval, and moves the
/// selection's end onto the row the scroll brought to the card's edge.
pub(crate) fn advance_card_autoscroll(app: &mut App, now: Instant) -> bool {
    let Some((id, direction, last)) = app.card_autoscroll else {
        return false;
    };
    if now.saturating_duration_since(last) < TRANSCRIPT_AUTOSCROLL_INTERVAL {
        return false;
    }
    app.card_autoscroll = Some((id, direction, now));
    if !app.scroll_card_viewport_by(id, isize::from(direction)) {
        return false;
    }
    let (Some(viewport), Some(start)) = (app.card_viewport_hit(id), app.card_viewport_start(id))
    else {
        return true;
    };
    if let Some(selection) = app
        .card_selection
        .as_mut()
        .filter(|selection| selection.id == id)
    {
        selection.cursor.0 = if direction < 0 {
            start
        } else {
            start + viewport.geometry.height.saturating_sub(1)
        };
    }
    true
}

/// Whether `event` leaves the transcript frame it painted unchanged: a left drag that repeats the
/// cell the selection already ends on, or the track row the scrollbar window is already dragged
/// to, paints exactly the frame that is on screen.
pub(crate) fn repeats_transcript_drag(event: &Event, app: &App, rows: &TranscriptRows) -> bool {
    let Event::Mouse(mouse) = event else {
        return false;
    };
    if !matches!(mouse.kind, MouseEventKind::Drag(MouseButton::Left)) {
        return false;
    }
    if app.transcript_scrollbar_drag {
        return rows.scrollbar.is_some_and(|scrollbar| {
            scrollbar.scroll_from_bottom_dragged(mouse.row, app.transcript_scrollbar_grab)
                == scrollbar.scroll.offset(app)
        });
    }
    match app.transcript_selection {
        Some(selection) => rows.drag_cell(&selection, *mouse).is_none(),
        None => true,
    }
}

/// Moves the hover cell to `pointer` and marks scroll activity when the pointer leaves the
/// scrollbar track.
///
/// A bare pointer report only follows the hover: it starts no selection, click, or scroll. Leaving
/// the track keeps an `Auto` track for the hide delay a scroll gets, the way pi marks scroll
/// activity when the hover ends.
pub(crate) fn set_pointer(app: &mut App, rows: &TranscriptRows, pointer: Option<(u16, u16)>) {
    let previous = app.pointer;
    app.pointer = pointer;
    let on_track = |(column, row): (u16, u16)| {
        rows.scrollbar
            .is_some_and(|scrollbar| scrollbar.hovered(column, row))
    };
    if previous.is_some_and(on_track) && !pointer.is_some_and(on_track) {
        app.mark_transcript_scroll(Instant::now());
    }
}

/// Whether `event` is a pointer move that stays in the cell the last report landed on, so the
/// frame it would paint is already on screen.
pub(crate) fn repeats_pointer_cell(event: &Event, app: &App) -> bool {
    matches!(
        event,
        Event::Mouse(mouse)
            if matches!(mouse.kind, MouseEventKind::Moved)
                && app.pointer == Some((mouse.column, mouse.row))
    )
}

/// The visible text of `line`, dropping the zero-width terminal sequences a span may carry.
pub(crate) fn line_text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| visible_span_text(&span.content))
        .collect()
}

/// Most spans are already plain text. A hyperlink keeps only its visible label.
pub(crate) fn visible_span_text(mut rest: &str) -> std::borrow::Cow<'_, str> {
    if !rest.contains('\x1b') {
        return std::borrow::Cow::Borrowed(rest);
    }
    let mut text = String::new();
    // ESC is a control character, so both ends of every copied run are grapheme boundaries.
    while let Some(escape) = rest.find('\x1b') {
        text.push_str(&rest[..escape]);
        rest = &rest[escape..];
        match terminal_escape_sequence_len(rest) {
            Some(len) => rest = &rest[len..],
            None => {
                text.push('\x1b');
                rest = &rest['\x1b'.len_utf8()..];
            }
        }
    }
    text.push_str(rest);
    std::borrow::Cow::Owned(text)
}

/// The text of `text` that covers the display-column cells `start..=end`.
pub(crate) fn slice_display_columns(text: &str, start: usize, end: usize) -> String {
    let mut selected = String::new();
    let mut column = 0usize;
    for grapheme in text.graphemes(true) {
        let width = grapheme_width(grapheme);
        if width == 0 {
            continue;
        }
        if column > end {
            break;
        }
        if column + width > start {
            selected.push_str(grapheme);
        }
        column += width;
    }
    selected
}

/// Restyles the cells of `line` in `start..=end` with a selection style that contrasts against the
/// cell's surface background, leaving every other cell and every frame glyph untouched.
///
/// Bare terminal rows keep the theme's `selectedBg` token (or reverse video when unset), while
/// tinted panel rows such as user messages elevate selection contrast and foreground readability.
/// Spans that embed a terminal escape sequence (such as an OSC 8 hyperlink) are split around the
/// sequence rather than through it, so the sequence keeps its terminal state.
pub(crate) fn highlight_selection_columns(
    line: Line<'static>,
    start: usize,
    end: usize,
) -> Line<'static> {
    let mut spans = Vec::new();
    let mut column = 0usize;
    let mut open_link: Option<String> = None;
    let line_bg = line.style.bg.filter(|&color| color != Color::Reset);
    let line_fg = line.style.fg.filter(|&color| color != Color::Reset);
    for span in line.spans {
        // A frame glyph is never part of the selection, so it never takes the highlight.
        if text::is_decoration(span.style) {
            column += display_width(&span.content);
            spans.push(span);
            continue;
        }
        let base = span.style;
        let surface_bg = base.bg.filter(|&color| color != Color::Reset).or(line_bg);
        let foreground = base.fg.filter(|&color| color != Color::Reset).or(line_fg);
        let selected_patch = theme::selection_style_for(surface_bg, foreground);
        let mut rest = span.content.as_ref();
        let mut run = String::new();
        let mut run_selected = false;
        while !rest.is_empty() {
            if let Some(len) = terminal_escape_sequence_len(rest) {
                let seq = &rest[..len];
                flush_selection_run(
                    &mut spans,
                    &mut run,
                    run_selected,
                    base,
                    selected_patch,
                    open_link.as_deref(),
                );
                if let Some(target) = parse_osc8_sequence(seq) {
                    open_link = target.map(|_| seq.to_owned());
                } else {
                    spans.push(text::span(base, seq.to_owned()));
                }
                rest = &rest[len..];
                continue;
            }
            let grapheme = rest
                .graphemes(true)
                .next()
                .expect("a non-empty string has a grapheme");
            let width = grapheme_width(grapheme);
            // A zero-width grapheme stays attached to its surrounding run instead of splitting
            // styling between a base character and its combining mark.
            let selected = if width == 0 {
                if run.is_empty() {
                    column >= start && column <= end
                } else {
                    run_selected
                }
            } else {
                column <= end && column + width > start
            };
            if !run.is_empty() && selected != run_selected {
                flush_selection_run(
                    &mut spans,
                    &mut run,
                    run_selected,
                    base,
                    selected_patch,
                    open_link.as_deref(),
                );
            }
            if run.is_empty() {
                run_selected = selected;
            }
            run.push_str(grapheme);
            column += width;
            rest = &rest[grapheme.len()..];
        }
        flush_selection_run(
            &mut spans,
            &mut run,
            run_selected,
            base,
            selected_patch,
            open_link.as_deref(),
        );
    }
    Line::from(spans).style(line.style)
}

/// Pushes the pending run of [`highlight_selection_columns`] with `base` patched by
/// `selected_patch` when the run lies inside the selection.
fn flush_selection_run(
    spans: &mut Vec<Span<'static>>,
    run: &mut String,
    run_selected: bool,
    base: Style,
    selected_patch: Style,
    open_link: Option<&str>,
) {
    if run.is_empty() {
        return;
    }
    let style = if run_selected {
        base.patch(selected_patch)
    } else {
        base
    };
    let text = std::mem::take(run);
    let content = match open_link {
        Some(open) => format!("{open}{text}\x1b]8;;\x1b\\"),
        None => text,
    };
    spans.push(text::span(style, content));
}

/// One column range the open search highlights on one document row.
#[derive(Clone, Copy)]
pub(crate) struct SearchHighlight {
    pub(crate) document_row: usize,
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) current: bool,
}

/// The column ranges the open search highlights in the visible document rows `start..end`.
///
/// `matches` and their segments follow document order, so a binary search skips the occurrences
/// that end above the window and the first one that starts below it ends the walk.
pub(crate) fn visible_search_highlights(
    search: &TranscriptSearch,
    start: usize,
    end: usize,
) -> Vec<SearchHighlight> {
    let first = search.matches.partition_point(|search_match| {
        search_match
            .segments
            .last()
            .is_none_or(|segment| segment.row < start)
    });
    let mut highlights = Vec::new();
    for (index, search_match) in search.matches[first..].iter().enumerate() {
        let Some(first_segment) = search_match.segments.first() else {
            continue;
        };
        if first_segment.row >= end {
            break;
        }
        let current = first + index == search.current;
        for segment in &search_match.segments {
            if segment.row >= start && segment.row < end {
                highlights.push(SearchHighlight {
                    document_row: segment.row,
                    start: segment.start,
                    end: segment.end,
                    current,
                });
            }
        }
    }
    highlights
}

/// The dark theme's default `searchMatchBg` colour (`okhsl(53 51% 24%)`).
#[cfg(test)]
pub(crate) const SEARCH_MATCH_BG: Color = Color::Rgb(78, 47, 27);
/// The background of the current match: orange, set apart from the other matches the way
/// a browser's find bar marks the match it moved to.
pub(crate) const SEARCH_CURRENT_BG: Color = Color::Rgb(0xff, 0x96, 0x32);
/// The dark theme's default `searchMatchText` colour (`okhsl(229 6% 67%)`).
pub(crate) const SEARCH_MATCH_TEXT: Color = Color::Rgb(157, 165, 169);
/// Dark ink with strong contrast against the bright orange current-match background.
const SEARCH_CURRENT_TEXT: Color = Color::Rgb(0x1b, 0x1b, 0x1f);

/// The style a search paints on a match.
///
/// Regular matches follow the active theme's `searchMatchBg` and `searchMatchText` tokens,
/// falling back gracefully to a contrasting ANSI yellow highlight on 16-color/indexed themes that
/// leave panel backgrounds unset. The current match stands out in bold orange (or an indexed
/// orange/yellow equivalent when the theme uses indexed colors).
pub(crate) fn search_match_style(current: bool) -> Style {
    search_match_style_for(
        current,
        theme::color("searchMatchBg"),
        theme::color("searchMatchText"),
        theme::color("text"),
    )
}

fn search_match_style_for(
    current: bool,
    match_bg: Option<Color>,
    match_text: Option<Color>,
    fallback_text: Option<Color>,
) -> Style {
    let match_bg = match_bg.filter(|color| *color != Color::Reset);
    let match_text = match_text.filter(|color| *color != Color::Reset);
    let fallback_text = fallback_text.filter(|color| *color != Color::Reset);
    if current {
        match match_bg {
            Some(Color::Rgb(..)) => Style::new()
                .fg(SEARCH_CURRENT_TEXT)
                .bg(SEARCH_CURRENT_BG)
                .add_modifier(Modifier::BOLD),
            Some(Color::Indexed(_)) => Style::new()
                .fg(Color::Indexed(16))
                .bg(Color::Indexed(208))
                .add_modifier(Modifier::BOLD),
            _ => Style::new()
                .fg(Color::Black)
                .bg(Color::LightYellow)
                .add_modifier(Modifier::BOLD),
        }
    } else {
        match match_bg {
            Some(bg) => {
                let fg = match_text.or(fallback_text).unwrap_or(match bg {
                    Color::Indexed(_) => Color::Black,
                    _ => SEARCH_MATCH_TEXT,
                });
                Style::new().fg(fg).bg(bg)
            }
            None => Style::new().fg(Color::Black).bg(Color::Yellow),
        }
    }
}

/// Restyles the cells of `line` in the half-open display-column `ranges`, leaving every other
/// cell untouched.
///
/// A span that embeds a terminal escape sequence (an OSC 8 hyperlink) is split around the
/// sequence rather than through it, so the sequence keeps its terminal state.
pub(crate) fn highlight_search_match_columns(
    line: Line<'static>,
    highlights: &[SearchHighlight],
) -> Line<'static> {
    let mut spans = Vec::new();
    let mut column = 0usize;
    let mut open_link: Option<String> = None;
    for span in line.spans {
        let base = span.style;
        let mut rest = span.content.as_ref();
        let mut run = String::new();
        let mut run_current: Option<bool> = None;
        while !rest.is_empty() {
            if let Some(len) = terminal_escape_sequence_len(rest) {
                let seq = &rest[..len];
                flush_search_run(
                    &mut spans,
                    &mut run,
                    &mut run_current,
                    base,
                    open_link.as_deref(),
                );
                if let Some(target) = parse_osc8_sequence(seq) {
                    open_link = target.map(|_| seq.to_owned());
                } else {
                    spans.push(text::span(base, seq.to_owned()));
                }
                rest = &rest[len..];
                continue;
            }
            let grapheme = rest
                .graphemes(true)
                .next()
                .expect("a non-empty string has a grapheme");
            let width = grapheme_width(grapheme);
            // A zero-width grapheme belongs to the run before it, so it keeps that run's style
            // instead of splitting the base character from its mark.
            let current = if width == 0 {
                run_current
            } else {
                highlights
                    .iter()
                    .find(|highlight| highlight.start < column + width && highlight.end > column)
                    .map(|highlight| highlight.current)
            };
            if !run.is_empty() && current != run_current {
                flush_search_run(
                    &mut spans,
                    &mut run,
                    &mut run_current,
                    base,
                    open_link.as_deref(),
                );
            }
            if run.is_empty() {
                run_current = current;
            }
            run.push_str(grapheme);
            column += width;
            rest = &rest[grapheme.len()..];
        }
        flush_search_run(
            &mut spans,
            &mut run,
            &mut run_current,
            base,
            open_link.as_deref(),
        );
    }
    Line::from(spans).style(line.style)
}

/// Pushes the pending run of [`highlight_search_match_columns`] with its base style patched by the
/// match style when the run lies in a highlight.
pub(crate) fn flush_search_run(
    spans: &mut Vec<Span<'static>>,
    run: &mut String,
    run_current: &mut Option<bool>,
    base: Style,
    open_link: Option<&str>,
) {
    if run.is_empty() {
        return;
    }
    let style = run_current
        .take()
        .map_or(base, |current| base.patch(search_match_style(current)));
    let text = std::mem::take(run);
    let content = match open_link {
        Some(open) => format!("{open}{text}\x1b]8;;\x1b\\"),
        None => text,
    };
    spans.push(text::span(style, content));
}

/// The display-column range a selection covers on one screen row, or `None` when the row lies
/// outside the drag. `document_row` is the row being painted, `left_pad` its own left margin, and
/// `width` the window's text width.
pub(crate) fn selection_columns(
    selection: &TranscriptSelection,
    document_row: usize,
    left_pad: usize,
    width: usize,
) -> Option<(usize, usize)> {
    let (first, last) = selection.ordered();
    if document_row < first.document_row || document_row > last.document_row {
        return None;
    }
    let last_column = left_pad.saturating_add(width).saturating_sub(1);
    let start = if document_row == first.document_row {
        usize::from(first.column)
    } else {
        left_pad
    };
    let end = if document_row == last.document_row {
        usize::from(last.column)
    } else {
        last_column
    };
    Some((start.min(last_column), end.min(last_column)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_match_style_uses_theme_tokens_and_falls_back_gracefully() {
        crate::widgets::init_test_theme();
        let dark_bg = theme::color("searchMatchBg").expect("dark theme sets searchMatchBg");
        let dark_fg = theme::color("searchMatchText").expect("dark theme sets searchMatchText");
        assert_eq!(
            search_match_style(false),
            Style::new().fg(dark_fg).bg(dark_bg)
        );

        let light_bg = theme::fixed_color("okhsl(56 22% 91%)").expect("light searchMatchBg");
        let light_fg = theme::fixed_color("okhsl(229 8% 47%)").expect("light searchMatchText");
        assert_eq!(
            search_match_style_for(false, Some(light_bg), Some(light_fg), None),
            Style::new().fg(light_fg).bg(light_bg)
        );
        let light_current = search_match_style_for(true, Some(light_bg), Some(light_fg), None);
        assert_eq!(light_current.bg, Some(SEARCH_CURRENT_BG));
        assert_eq!(light_current.fg, Some(SEARCH_CURRENT_TEXT));
        assert!(light_current.add_modifier.contains(Modifier::BOLD));

        // 16-color indexed system theme leaves panel backgrounds unset.
        assert_eq!(
            search_match_style_for(false, None, None, None),
            Style::new().fg(Color::Black).bg(Color::Yellow)
        );
        assert_eq!(
            search_match_style_for(true, None, None, None),
            Style::new()
                .fg(Color::Black)
                .bg(Color::LightYellow)
                .add_modifier(Modifier::BOLD)
        );

        // 256-color custom theme keeps indexed colours without forcing 24-bit RGB.
        assert_eq!(
            search_match_style_for(
                false,
                Some(Color::Indexed(226)),
                Some(Color::Indexed(16)),
                None
            ),
            Style::new().fg(Color::Indexed(16)).bg(Color::Indexed(226))
        );
        assert_eq!(
            search_match_style_for(
                true,
                Some(Color::Indexed(226)),
                Some(Color::Indexed(16)),
                None
            ),
            Style::new()
                .fg(Color::Indexed(16))
                .bg(Color::Indexed(208))
                .add_modifier(Modifier::BOLD)
        );
    }

    #[test]
    fn highlight_search_match_columns_preserves_osc8_hyperlinks_across_split_runs() {
        crate::widgets::init_test_theme();
        let open = "\x1b]8;;https://example.com/docs\x1b\\";
        let close = "\x1b]8;;\x1b\\";
        let line = Line::from(vec![text::span(
            Style::default(),
            format!("{open}hello world{close}"),
        )]);
        let highlighted = highlight_search_match_columns(
            line,
            &[SearchHighlight {
                document_row: 0,
                start: 6,
                end: 11,
                current: true,
            }],
        );

        let mut buffer = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 12, 1));
        crate::paint::paint_text_line(&mut buffer, 0, &highlighted);
        assert_eq!(buffer[(0, 0)].symbol(), format!("{open}hello {close}"));
        assert_eq!(buffer[(6, 0)].symbol(), format!("{open}world{close}"));
    }

    #[test]
    fn selection_style_contrasts_against_panel_surfaces_and_preserves_legibility() {
        crate::widgets::init_test_theme();
        let dark_selected = theme::color("selectedBg").expect("dark theme sets selectedBg");
        let dark_user_bg = theme::color("userMessageBg").expect("dark theme sets userMessageBg");
        let dark_user_text =
            theme::color("userMessageText").expect("dark theme sets userMessageText");
        let dark_link = theme::color("mdLink").expect("dark theme sets mdLink");

        // Bare terminal backgrounds keep `selectedBg` directly without changing fg or modifiers.
        assert_eq!(
            theme::selection_style_with(
                Some(dark_selected),
                None,
                Some(dark_user_text),
                Some(dark_user_text),
            ),
            Style::new().bg(dark_selected)
        );

        // Identical RGB panel and selection tokens (built-in `light` and generated `system` themes)
        // must step away from the surface while keeping foreground text legible.
        let light_bg = theme::fixed_color("okhsl(235 19% 91%)").expect("light blueBg");
        let light_text = theme::fixed_color("okhsl(225 5% 27%)").expect("light text");
        let system_dark_bg = theme::fixed_color("okhsl(231.5 42% 25%)").expect("system dark bg");
        let system_dark_text = theme::fixed_color("okhsl(231.5 4% 89%)").expect("system dark text");
        for (label, panel_bg, text_fg) in [
            ("light identical", light_bg, light_text),
            ("system dark identical", system_dark_bg, system_dark_text),
        ] {
            let style = theme::selection_style_with(
                Some(panel_bg),
                Some(panel_bg),
                Some(text_fg),
                Some(text_fg),
            );
            let bg = style.bg.expect("RGB selection produces a background color");
            assert_ne!(bg, panel_bg, "{label}: selection must differ from surface");
            let bg_contrast = theme::color_wcag_contrast(bg, panel_bg).expect("RGB contrast");
            assert!(
                bg_contrast >= 1.65,
                "{label}: expected >= 1.65 surface contrast, got {bg_contrast:.2}"
            );
            let effective_fg = style.fg.unwrap_or(text_fg);
            let fg_contrast = theme::color_wcag_contrast(effective_fg, bg).expect("fg contrast");
            assert!(
                fg_contrast >= 4.5,
                "{label}: expected >= 4.5 text contrast, got {fg_contrast:.2}"
            );
        }

        // Close dark RGB tokens (`dark.json` `userBg` vs `blueBg`) elevate the background, leave
        // legible `userMessageText` untouched, and upgrade low-contrast foregrounds.
        let dark_plain = theme::selection_style_with(
            Some(dark_selected),
            Some(dark_user_bg),
            Some(dark_user_text),
            Some(dark_user_text),
        );
        let dark_plain_bg = dark_plain.bg.expect("dark selection background");
        assert!(
            theme::color_wcag_contrast(dark_plain_bg, dark_user_bg).expect("contrast") >= 1.65,
            "dark user message selection must clearly stand apart from userMessageBg"
        );
        assert_eq!(
            dark_plain.fg, None,
            "already-legible userMessageText keeps its own foreground"
        );

        for (label, low_fg) in [
            ("mdLink", dark_link),
            ("SEARCH_CURRENT_TEXT", SEARCH_CURRENT_TEXT),
        ] {
            let upgraded = theme::selection_style_with(
                Some(dark_selected),
                Some(dark_user_bg),
                Some(low_fg),
                Some(dark_user_text),
            );
            let bg = upgraded.bg.expect("selection background");
            let fg = upgraded
                .fg
                .expect("low-contrast foreground must be upgraded");
            let fg_contrast = theme::color_wcag_contrast(fg, bg).expect("fg contrast");
            assert!(
                fg_contrast >= 4.5,
                "{label}: upgraded foreground contrast was {fg_contrast:.2}"
            );
        }

        // 256-color custom themes stay within `Color::Indexed` instead of forcing 24-bit RGB.
        let indexed = theme::selection_style_with(
            Some(Color::Indexed(25)),
            Some(Color::Indexed(25)),
            Some(Color::Indexed(255)),
            Some(Color::Indexed(255)),
        );
        let indexed_bg = indexed.bg.expect("indexed selection background");
        assert!(
            matches!(indexed_bg, Color::Indexed(_)),
            "expected indexed color, got {indexed_bg:?}"
        );
        assert!(
            theme::color_wcag_contrast(indexed_bg, Color::Indexed(25)).expect("contrast") >= 1.65
        );

        // Identical ANSI-16 colors and unset `selectedBg` fall back to reverse video.
        assert_eq!(
            theme::selection_style_with(Some(Color::Blue), Some(Color::Blue), None, None),
            Style::new().add_modifier(Modifier::REVERSED)
        );
        assert_eq!(
            theme::selection_style_with(None, Some(dark_user_bg), Some(dark_user_text), None),
            Style::new().add_modifier(Modifier::REVERSED)
        );
    }

    #[test]
    fn highlight_selection_columns_splits_osc8_hyperlinks_on_panel_rows() {
        crate::widgets::init_test_theme();
        let open = "\x1b]8;;https://example.com/docs\x1b\\";
        let close = "\x1b]8;;\x1b\\";
        let user_bg = theme::color("userMessageBg").expect("dark theme sets userMessageBg");
        let band = text::user_message_band_row(
            Line::from(vec![text::span(
                theme::fg("mdLink"),
                format!("{open}hello world{close}"),
            )]),
            16,
        );

        let highlighted = highlight_selection_columns(band, 6, 10);
        let mut buffer = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 16, 1));
        crate::paint::paint_text_line(&mut buffer, 0, &highlighted);

        assert_eq!(buffer[(0, 0)].symbol(), format!("{open}hello {close}"));
        assert_eq!(buffer[(0, 0)].bg, user_bg);
        assert_eq!(buffer[(6, 0)].symbol(), format!("{open}world{close}"));
        assert_ne!(buffer[(6, 0)].bg, user_bg);
        assert!(theme::color_wcag_contrast(buffer[(6, 0)].bg, user_bg).expect("contrast") >= 1.65);
    }
}
