use super::*;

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
        3 => rows.line_bounds(cell.row),
        _ => None,
    };
    let (anchor, cursor, dragged) = match range {
        Some((start, end)) => (
            TranscriptCell {
                row: cell.row,
                column: start,
            },
            TranscriptCell {
                row: cell.row,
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
        window_start: rows.first_line,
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
    app.scroll_from_bottom = 0;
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
    selection.dragged = true;
    // A drag ends the click sequence, so the release that follows cannot count as another click.
    app.transcript_last_click = None;
    true
}

/// Applies one left release to the transcript and returns the text copy-on-select copies.
///
/// Pi keeps a drag selection highlighted after copying it, so the selection survives the release
/// and only a new press, the wheel, or a window change drops it. A release without a drag is a
/// click: it still toggles the tool detail, thinking run, or summary card it landed on and ends the
/// selection.
pub(crate) fn apply_transcript_release(
    app: &mut App,
    rows: &TranscriptRows,
    tool_detail_rows: &[(u64, u16)],
    thinking_run_rows: &[(usize, u16)],
    summary_card_rows: &[(EntryId, u16)],
) -> Option<String> {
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
    if let Some((detail_id, _)) = tool_detail_rows
        .iter()
        .find(|(_, row)| *row == selection.anchor.row)
    {
        app.toggle_tool_detail_by_id(*detail_id);
    } else if let Some((run, _)) = thinking_run_rows
        .iter()
        .find(|(_, row)| *row == selection.anchor.row)
    {
        app.toggle_thinking_run(*run);
    } else if let Some((card, _)) = summary_card_rows
        .iter()
        .find(|(_, row)| *row == selection.anchor.row)
    {
        app.toggle_summary_card(*card);
    }
    None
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
/// The visible text of `line`, dropping the zero-width terminal sequences a span may carry.
pub(crate) fn line_text(line: &Line<'_>) -> String {
    let mut text = String::new();
    for span in &line.spans {
        let mut rest = span.content.as_ref();
        while !rest.is_empty() {
            if let Some(len) = terminal_escape_sequence_len(rest) {
                rest = &rest[len..];
                continue;
            }
            let grapheme = rest
                .graphemes(true)
                .next()
                .expect("a non-empty string has a grapheme");
            text.push_str(grapheme);
            rest = &rest[grapheme.len()..];
        }
    }
    text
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

/// Restyles the cells of `line` in `start..=end` with the `selectedBg` token, leaving every other
/// cell untouched.
///
/// Spans that embed a terminal escape sequence (an OSC 8 hyperlink) are kept whole so splitting
/// them cannot break the sequence; they simply keep their own background.
pub(crate) fn highlight_selection_columns(
    line: Line<'static>,
    start: usize,
    end: usize,
) -> Line<'static> {
    let background = theme::bg("selectedBg");
    let mut spans = Vec::new();
    let mut column = 0usize;
    for span in line.spans {
        if span.content.contains('\x1b') {
            column += display_width(&span.content);
            spans.push(span);
            continue;
        }
        let mut run = String::new();
        let mut run_selected = false;
        for grapheme in span.content.graphemes(true) {
            let width = grapheme_width(grapheme);
            let selected = width > 0 && column <= end && column + width > start;
            if !run.is_empty() && selected != run_selected {
                let style = if run_selected {
                    span.style.patch(background)
                } else {
                    span.style
                };
                spans.push(text::span(style, std::mem::take(&mut run)));
            }
            if run.is_empty() {
                run_selected = selected;
            }
            run.push_str(grapheme);
            column += width;
        }
        if !run.is_empty() {
            let style = if run_selected {
                span.style.patch(background)
            } else {
                span.style
            };
            spans.push(text::span(style, run));
        }
    }
    Line::from(spans).style(line.style)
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

/// The style the open search paints on a match: the `searchMatchText` foreground on the
/// `searchMatchBg` background, underlined like pi, and bold plus inverse for the current one.
pub(crate) fn search_match_style(current: bool) -> Style {
    let style = theme::style(Some("searchMatchText"), Some("searchMatchBg"));
    if current {
        style.add_modifier(Modifier::BOLD | Modifier::REVERSED)
    } else {
        style.add_modifier(Modifier::UNDERLINED)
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
    for span in line.spans {
        let base = span.style;
        let mut rest = span.content.as_ref();
        let mut run = String::new();
        let mut run_current: Option<bool> = None;
        while !rest.is_empty() {
            if let Some(len) = terminal_escape_sequence_len(rest) {
                flush_search_run(&mut spans, &mut run, &mut run_current, base);
                spans.push(text::span(base, rest[..len].to_owned()));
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
                flush_search_run(&mut spans, &mut run, &mut run_current, base);
            }
            if run.is_empty() {
                run_current = current;
            }
            run.push_str(grapheme);
            column += width;
            rest = &rest[grapheme.len()..];
        }
        flush_search_run(&mut spans, &mut run, &mut run_current, base);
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
) {
    if run.is_empty() {
        return;
    }
    let style = run_current
        .take()
        .map_or(base, |current| base.patch(search_match_style(current)));
    spans.push(text::span(style, std::mem::take(run)));
}

/// The display-column range a selection covers on one screen row, or `None` when the row lies
/// outside the drag.
pub(crate) fn selection_columns(
    selection: &TranscriptSelection,
    row: u16,
    left_pad: usize,
    width: usize,
) -> Option<(usize, usize)> {
    let (first, last) = selection.ordered();
    if row < first.row || row > last.row {
        return None;
    }
    let last_column = left_pad.saturating_add(width).saturating_sub(1);
    let start = if row == first.row {
        usize::from(first.column)
    } else {
        left_pad
    };
    let end = if row == last.row {
        usize::from(last.column)
    } else {
        last_column
    };
    Some((start.min(last_column), end.min(last_column)))
}
