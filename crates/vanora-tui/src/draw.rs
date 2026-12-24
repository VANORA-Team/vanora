use super::*;

/// Only the tab editing the margin previews its draft. Other tabs keep the saved layout.
fn frame_margins(app: &App) -> preferences::FrameMargins {
    app.frame_margins_draft
        .unwrap_or_else(preferences::frame_margins)
}

/// Shrink all four margins together so tiny panes keep their rows and columns for content.
pub(crate) fn frame_viewport(app: &App, area: Rect) -> Rect {
    let inset = frame_margins(app)
        .size
        .min(area.width.saturating_sub(22) / 2)
        .min(area.height.saturating_sub(10) / 2);
    Rect::new(
        area.x.saturating_add(inset),
        area.y.saturating_add(inset),
        area.width - inset * 2,
        area.height - inset * 2,
    )
}

/// Translates an outer screen pointer coordinate into viewport-local coordinates when the frame is
/// rendered inside an inset viewport.
fn local_pointer(pointer: Option<(u16, u16)>, offset: (u16, u16)) -> Option<(u16, u16)> {
    let (column, row) = pointer?;
    Some((column.checked_sub(offset.0)?, row.checked_sub(offset.1)?))
}

/// Splits any leading OSC 133 semantic zone markers (`\x1b]133;...\x07`) from a cell symbol so
/// they can ride on column 0 of the outer terminal row after blitting an inset viewport.
fn split_osc133_prefix(symbol: &str) -> Option<(&str, &str)> {
    let mut split = 0usize;
    while let Some(rest) = symbol.get(split..) {
        if !rest.starts_with("\x1b]133;") {
            break;
        }
        let Some(bel) = rest.find('\x07') else {
            break;
        };
        split += bel + 1;
    }
    (split > 0).then(|| symbol.split_at(split))
}

pub(crate) fn paint_line(frame: &mut Frame, row: usize, line: Line<'static>) {
    let area = frame.area();
    let row = row.min(usize::from(u16::MAX)) as u16;
    if row >= area.height {
        return;
    }
    paint::paint_text_line(frame.buffer_mut(), row, &line);
}

/// Paints `line` into `row` starting at `column`, leaving the cells before and after it alone.
///
/// A row that floats over the document must not blank the columns beside it the way
/// [`paint_line`] blanks its whole row. It does own the cells it covers, though: `set_line` only
/// patches a cell's style, so a span that leaves its background unset (a border, a blank) would
/// let what the document painted there show through it, such as a search match's highlight under
/// the search box. The covered cells are cleared first for that reason.
pub(crate) fn paint_line_at(frame: &mut Frame, row: usize, column: usize, line: &Line<'static>) {
    let area = frame.area();
    let (Ok(row), Ok(column)) = (u16::try_from(row), u16::try_from(column)) else {
        return;
    };
    if row >= area.height || column >= area.width {
        return;
    }
    let width = area.width.saturating_sub(column);
    let covered = u16::try_from(text::line_width(line))
        .unwrap_or(u16::MAX)
        .min(width);
    let buffer = frame.buffer_mut();
    for x in column..column + covered {
        buffer[(x, row)].reset();
    }
    buffer.set_line(column, row, line, width);
}

/// Paints `app`'s live flash against the top-right corner of the first document row.
///
/// The pinned tab strip keeps row 0, so the flash takes the row below it, over whatever an
/// overlay painted there. Pi draws the message in reverse video with one blank cell on each side.
pub(crate) fn paint_flash(frame: &mut Frame, app: &App) {
    paint_flash_in(frame, app, frame.area());
}

pub(crate) fn paint_flash_in(frame: &mut Frame, app: &App, bounds: Rect) {
    let Some(flash) = app.flash.as_ref() else {
        return;
    };
    let width = usize::from(bounds.width);
    if width == 0 || bounds.height < 2 {
        return;
    }
    let (text, text_width) = truncate_fragment_to_width(&format!(" {} ", flash.message), width);
    if text_width == 0 {
        return;
    }
    let line = text::line(vec![text::span(
        Style::default().add_modifier(Modifier::REVERSED),
        text,
    )]);
    paint_line_at(
        frame,
        usize::from(bounds.y) + 1,
        usize::from(bounds.right()).saturating_sub(text_width),
        &line,
    );
}

/// Paints pi's jump-to-latest label over the last transcript row while the reader is scrolled away
/// from the end, and reports the cells a press lands on.
///
/// The label is centered in the transcript's text width and cut short of the scrollbar column, so
/// it never hides the track the pointer may be dragging. `column_width` is the transcript's own
/// column, which the agents sidebar narrows, so the label never runs under the sidebar either. An
/// open search or a picker owns the keyboard and the rows around the label, so neither leaves it on
/// screen.
pub(crate) fn paint_jump_to_latest(
    frame: &mut Frame,
    app: &App,
    row: usize,
    left_pad: usize,
    text_width: usize,
    column_width: usize,
) -> Option<JumpToLatestHit> {
    if app.search.is_some() {
        return None;
    }
    let key = app.keymap.current().display_keys(keymap::ALT_SCREEN_BOTTOM);
    let label = format!(" ↓ Jump to latest message · {key} ");
    let label_width = display_width(&label);
    let column = left_pad.saturating_add(text_width.saturating_sub(label_width) / 2);
    let text_edge = left_pad.saturating_add(text_width);
    let right_edge = widgets::scrollbar::transcript_column(
        u16::try_from(column_width).unwrap_or(u16::MAX),
        app.scrollbar_mode,
    )
    .map_or(text_edge, usize::from);
    let (text, width) = truncate_fragment_to_width(&label, right_edge.saturating_sub(column));
    if width == 0 {
        return None;
    }
    let line = text::line(vec![text::span(
        theme::style(Some("text"), Some("selectedBg")),
        text,
    )]);
    paint_line_at(frame, row, column, &line);
    Some(JumpToLatestHit {
        row: u16::try_from(row).ok()?,
        column: u16::try_from(column).ok()?,
        width: u16::try_from(width).ok()?,
    })
}

/// The rows the dock gives the composer's top border (status band), its bottom border, and the
/// working row above it at `height`.
///
/// The top border stays while the terminal has three rows, the bottom border closes the rounded
/// frame from five rows up, and the working row is the first to go on a short terminal, below
/// seven rows.
pub(crate) fn status_rows_for_height(height: u16) -> (usize, usize, usize) {
    let band = usize::from(height >= 3);
    let bottom = usize::from(height >= 5);
    let working = usize::from(height >= 7);
    (band, bottom, working)
}

/// Horizontal padding inside the transcript. A zero-margin layout uses the whole width.
pub(crate) fn output_padding(app: &App) -> usize {
    if frame_margins(app).size == 0 {
        0
    } else {
        app.output_pad.min(1)
    }
}

/// The inner columns between the composer's side rails and editor padding.
pub(crate) fn composer_text_slot(app: &App, width: usize) -> usize {
    let editor_padding = app.editor_padding_x.min(3);
    width
        .saturating_sub(widgets::text::FRAME_COLUMNS + editor_padding * 2)
        .max(1)
}

/// The columns the prompt wraps to in an editor `width` columns wide: the inner width of the
/// rounded frame less one column kept free for the block cursor at the end of a full row, so the
/// right border rail never shifts. The frame and the key handler share it, so moving the cursor
/// between wrapped rows follows the rows on screen.
pub(crate) fn prompt_input_width(app: &App, width: usize) -> usize {
    composer_text_slot(app, width).saturating_sub(1).max(1)
}

/// The width the editor gets inside the terminal viewport: the main column, which the
/// subagent sidebar, while it is on screen, takes its columns from.
pub(crate) fn editor_width(app: &App, width: u16, height: u16) -> usize {
    let viewport = frame_viewport(app, Rect::new(0, 0, width, height));
    usize::from(main_column_width(app, width, viewport.width).max(1))
}

/// The rows that open the transcript document: the welcome block, then the progress summary while
/// the session has a goal or a plan.
pub(crate) fn document_opening(app: &App, width: usize) -> Vec<Line<'static>> {
    let mut rows = widgets::header::header(app, width);
    if let Some(summary) = widgets::progress::progress_summary(app) {
        rows.push(summary);
    }
    rows
}

/// The left column and the width of the floating search box.
///
/// Pi anchors the box in the top-right corner, one column in from the right edge, as wide as 40% of
/// the terminal but never narrower than 32 columns.
pub(crate) fn search_box_area(width: usize) -> (usize, usize) {
    let box_width = (width * 2 / 5).max(32).min(width.saturating_sub(2)).max(3);
    (width.saturating_sub(box_width + 1), box_width)
}

/// Paints the open search box over the document and reports the screen cells of its navigation
/// buttons.
///
/// The box floats in the top-right corner of the screen: it holds no dock row, so opening the
/// search moves neither the transcript nor the editor, and it paints after the transcript so the
/// document shows through beside it. The pointer cell a `Moved` report updates decides the hover,
/// so the button under it is painted on `selectedBg`; the box is laid out twice for that, once for
/// the columns the buttons cover and once with the highlight.
pub(crate) fn paint_search_box(
    frame: &mut Frame,
    app: &App,
    search: &TranscriptSearch,
    width: usize,
    pointer_offset: (u16, u16),
) -> SearchButtonHits {
    let (column, box_width) = search_box_area(width);
    let keymap = app.keymap.current();
    let previous = search_button_key(&keymap, keymap::ALT_SCREEN_SEARCH_PREVIOUS);
    let next = search_button_key(&keymap, keymap::ALT_SCREEN_SEARCH_NEXT);
    let labels = widgets::status::SearchButtons {
        previous: &previous,
        next: &next,
        hovered: None,
    };
    let mut laid_out = widgets::status::search_box(search, box_width, &labels);
    // The buttons sit on the box's last row. The pinned tab strip holds screen row 0, so the box
    // starts on the first document row.
    let buttons_row = 1 + laid_out.rows.len().saturating_sub(1);
    let hovered =
        local_pointer(app.pointer, pointer_offset).and_then(|(pointer_column, pointer_row)| {
            if usize::from(pointer_row) != buttons_row {
                return None;
            }
            laid_out.button_at(usize::from(pointer_column).checked_sub(column)?)
        });
    if let Some(button) = hovered {
        laid_out = widgets::status::search_box(
            search,
            box_width,
            &widgets::status::SearchButtons {
                hovered: Some(button),
                ..labels
            },
        );
    }
    for (offset, line) in laid_out.rows.iter().enumerate() {
        paint_line_at(frame, 1 + offset, column, line);
    }
    SearchButtonHits {
        row: u16::try_from(buttons_row).unwrap_or(u16::MAX),
        previous: search_button_columns(column, laid_out.previous.as_ref()),
        next: search_button_columns(column, laid_out.next.as_ref()),
    }
}

/// The first key that runs `action`, which a navigation button names beside its arrow: the box has
/// one key's worth of room per button rather than every binding the keymap holds.
fn search_button_key(keymap: &keymap::Keymap, action: &str) -> String {
    keymap
        .action_keys(action)
        .first()
        .cloned()
        .unwrap_or_else(|| "unbound".to_owned())
}

/// The screen columns of a box-relative button span, `None` when the box paints no button there.
fn search_button_columns(
    column: usize,
    span: Option<&std::ops::Range<usize>>,
) -> Option<std::ops::Range<u16>> {
    let span = span?;
    Some(u16::try_from(column + span.start).ok()?..u16::try_from(column + span.end).ok()?)
}

/// The bar a user message carries in the transcript's left margin.
pub(crate) const USER_MESSAGE_BAR: &str = "▌";

/// The transcript rows the pinned progress dock always leaves above it; on a terminal with fewer
/// to spare the dock folds, then gives way.
const MIN_TRANSCRIPT_ROWS_UNDER_PROGRESS: usize = 4;

/// Wrapped transcript rows for the chat area: the rows that open the document (the header line and
/// the progress summary), the cached transcript lines, and the text appended after them (streamed
/// tool calls, interaction prompts, pickers, the login panel).
///
/// The three parts scroll as one document, so the opening rows count towards the line count that
/// the transcript window, the scrollbar, and the scroll state work with.
pub(crate) fn overlay_lines(lines: &[Line<'static>], width: usize) -> Vec<Line<'static>> {
    overlay_rows_starts(lines, width).0
}

/// [`overlay_lines`] with the row the wrapped rows of every source row start on.
///
/// `starts` has one entry per source row, and the rows that were dropped share the start of the
/// row after them, so `starts[source]..starts[source + 1]` is the span the source row paints in.
pub(crate) fn overlay_rows_starts(
    lines: &[Line<'static>],
    width: usize,
) -> (Vec<Line<'static>>, Vec<usize>) {
    let dropped = usize::from(
        lines
            .first()
            .is_some_and(|first| widgets::text::line_width(first) == 0),
    );
    let mut wrapped = Vec::new();
    let mut starts = Vec::with_capacity(lines.len());
    for (index, line) in lines.iter().enumerate() {
        starts.push(wrapped.len());
        if index < dropped {
            continue;
        }
        wrapped.extend(widgets::text::wrap_lines(std::slice::from_ref(line), width));
    }
    (wrapped, starts)
}

/// The columns of the tab strip a press reaches.
pub(crate) struct TabStripHits {
    pub(crate) tabs: Vec<TabHit>,
    /// The `+` that opens a new session.
    pub(crate) new_tab: Option<(u16, u16)>,
    /// The button that opens the history search.
    pub(crate) history_search: Option<(u16, u16)>,
}

/// Paints the tab strip on row 0 and returns the columns a press reaches: each tab's, the `+`
/// that opens a new session, and the button that opens the history search, kept apart at the
/// right end the way a toolbar keeps its tools. A tab already showing the search has no button.
pub(crate) fn paint_tab_strip(
    frame: &mut Frame,
    app: &App,
    tabs: &[Tab],
    active_tab: usize,
    width: usize,
) -> TabStripHits {
    const HISTORY_ICON: &str = "⌕ ";
    const HISTORY_LABEL: &str = "Search history";
    let history_width = display_width(HISTORY_ICON) + display_width(HISTORY_LABEL) + 1;
    let show_history = width >= history_width + 10
        && app.history_search.is_none()
        && tabs.get(active_tab).is_some_and(history_search::available);
    let tab_width = if show_history {
        width - history_width - 1
    } else {
        width
    };
    let (mut tab_strip, tab_hits, new_tab) =
        widgets::tab_strip::tab_strip(tabs, active_tab, tab_width, app.spinner_frame);
    let history_search = show_history.then(|| {
        let start = width - history_width;
        let gap = start.saturating_sub(text::line_width(&tab_strip));
        tab_strip.spans.push(text::plain(" ".repeat(gap)));
        tab_strip
            .spans
            .push(text::span(theme::fg("accent"), HISTORY_ICON));
        tab_strip
            .spans
            .push(text::span(theme::fg("muted"), HISTORY_LABEL));
        tab_strip.spans.push(text::plain(" "));
        (start as u16, (start + history_width - 2) as u16)
    });
    paint_line(frame, 0, tab_strip);
    TabStripHits {
        tabs: tab_hits,
        new_tab,
        history_search,
    }
}

/// The layout the conversation view asks of `app`'s transcript at `width` columns.
pub(crate) fn conversation_request<'a>(
    app: &'a App,
    width: usize,
    tool_details_key: &'a str,
) -> TranscriptRenderRequest<'a> {
    TranscriptRenderRequest {
        expanded: &app.expanded_tool_details,
        all_tool_details_expanded: app.all_tool_details_expanded,
        focused: app.focused_tool_detail_id(),
        width,
        workspace_root: app.workspace_root.as_deref(),
        hide_thinking: !app.show_thinking_blocks,
        toggled_thinking: &app.toggled_thinking_runs,
        summary_cards_expanded: app.summary_cards_expanded,
        toggled_summary_cards: &app.toggled_summary_cards,
        tool_details_key,
    }
}

/// Paints `app`'s conversation into `window` the way the main view does, with `prefix` opening
/// the document and `extra` closing it.
pub(crate) fn draw_conversation(
    frame: &mut Frame,
    app: &App,
    prefix: Vec<Line<'static>>,
    extra: Vec<Line<'static>>,
    width: usize,
    window: TranscriptWindow,
) -> TranscriptHitRows {
    let tool_details_key = app.keymap.current().display_keys(keymap::TOOLS_EXPAND);
    let request = conversation_request(app, width, &tool_details_key);
    app.transcript
        .with_rendered_images(&request, window.image_cell_size, |rendered| {
            let lines = TranscriptLines::with_cached(prefix, rendered, extra);
            let mut hits = draw_transcript_lines(frame, app, &lines, Some(rendered), window);
            // The document row a pending search anchor landed on, for the frame loop to move the
            // search there.
            hits.anchor_row = app
                .pending_search_anchor
                .map(|offset| lines.document_line(rendered.line_at_text(offset)));
            hits
        })
}

/// Paints one transcript line into its screen row, with the output padding in front of it.
pub(crate) fn draw_transcript_lines(
    frame: &mut Frame,
    app: &App,
    lines: &TranscriptLines<'_>,
    rendered: Option<&RenderedTranscript<'_>>,
    window: TranscriptWindow,
) -> TranscriptHitRows {
    let total = lines.line_count();
    let output_rows = window.rows;
    let left_pad = window.left_pad;
    let transcript_start = window.start_row;
    let selectable = window.selectable;
    // The transcript owns the main column, not the whole frame: while the agents sidebar shows it
    // takes the right of the screen, so every right-edge geometry here (the track, the text width a
    // selection maps back through, the link and image edges) is measured against the column.
    let sidebar_check_width = window.outer_width.unwrap_or(frame.area().width);
    let column_width_u16 = main_column_width(app, sidebar_check_width, frame.area().width);
    let column_width = usize::from(column_width_u16);
    let band_width = column_width.saturating_sub(usize::from(
        app.scrollbar_mode == preferences::ScrollbarMode::Always && column_width > 1,
    ));
    let scroll = if app.durable_panel.is_some() {
        TranscriptScroll::Transcript
    } else if app.show_team {
        TranscriptScroll::Team
    } else if app.agent_view.is_some()
        || (app.sidebar_focused && !crate::subagent_sidebar_visible(app, sidebar_check_width))
    {
        TranscriptScroll::Preview
    } else if app.show_todos {
        TranscriptScroll::Todos
    } else if app.show_info_page {
        TranscriptScroll::InfoPage
    } else {
        TranscriptScroll::Transcript
    };
    // The wheel and the keys may ask for more rows than lie above the window, so the window stops
    // at the document's top here; an unclamped offset would end it early and leave its lower rows
    // blank.
    let max_offset = total.saturating_sub(output_rows);
    let scroll_from_bottom = if scroll == TranscriptScroll::Transcript {
        app.transcript_offset_for_frame(max_offset)
    } else if scroll == TranscriptScroll::Preview && app.agent_view.is_some() {
        // The agent page keeps the rows a reader scrolled to while it grows.
        app.agent_page_offset(total).min(max_offset)
    } else {
        scroll.offset(app).min(max_offset)
    };
    let mut end = total - scroll_from_bottom;
    let mut start = end.saturating_sub(output_rows);
    let mut revealed_scroll = None;
    let mut reading_source = None;
    if scroll == TranscriptScroll::Transcript
        && let (Some(rendered), Some(point)) = (rendered, app.frozen_transcript_source())
        && let Some(source) = app
            .transcript
            .resolve_source(point.revision, point.start..point.end)
        && let Some((line, _)) = rendered.find_source(source.clone(), false)
    {
        let top = lines.document_line(line);
        start = top.min(max_offset);
        end = (start + output_rows).min(total);
        let offset = total - end;
        if offset != scroll_from_bottom {
            revealed_scroll = Some(offset);
        }
        // Keep the original reading position when a wider row includes text before it.
        if start == top {
            reading_source = Some(TranscriptSourcePoint {
                revision: rendered.source_revision,
                start: source.start,
                end: source.end,
            });
        }
    }
    // A reveal brings the focused card's first row into the window once. The frame reports the
    // offset it settled on and the frame loop adopts it and drops the reveal, so the wheel and the
    // scrollbar move the window freely afterwards instead of being pulled back to the card.
    if app.reveal_focused_tool_detail
        && matches!(scroll, TranscriptScroll::Transcript)
        && let Some(focused_line) = rendered
            .and_then(|rendered| rendered.focused_line())
            .map(|line| lines.document_line(line))
    {
        if focused_line < start || focused_line >= end {
            start = focused_line;
            end = (start + output_rows).min(total);
            reading_source = None;
        }
        revealed_scroll = Some(total.saturating_sub(end));
    }
    // A card that just expanded or collapsed keeps its top border on the window row it was on,
    // so it grows or shrinks in place; the frame loop adopts the offset like a reveal's.
    if let Some((id, offset)) = app.card_anchor
        && matches!(scroll, TranscriptScroll::Transcript)
        && let Some(card_line) = rendered
            .and_then(|rendered| {
                rendered
                    .tool_detail_lines()
                    .iter()
                    .find(|(detail, _)| *detail == id)
                    .map(|(_, line)| *line)
            })
            .map(|line| lines.document_line(line))
    {
        start = card_line
            .saturating_sub(offset)
            .min(total.saturating_sub(output_rows));
        end = (start + output_rows).min(total);
        revealed_scroll = Some(total.saturating_sub(end));
        reading_source = None;
    }
    let mut hits = TranscriptHitRows {
        revealed_scroll,
        ..TranscriptHitRows::default()
    };
    if let Some(rendered) = rendered {
        hits.transcript.source_revision = Some(rendered.source_revision);
        if scroll == TranscriptScroll::Transcript && end < total {
            hits.transcript.reading_source = reading_source
                .or_else(|| rendered.reading_source_at(start.checked_sub(lines.prefix.len())?));
        }
    }
    if selectable {
        hits.transcript.first_row = transcript_start.min(usize::from(u16::MAX)) as u16;
        hits.transcript.first_line = start;
        hits.transcript.prefix_rows = lines.prefix.len();
        hits.transcript.left_pad = left_pad.min(usize::from(u16::MAX)) as u16;
        hits.transcript.width = column_width
            .saturating_sub(left_pad.saturating_mul(2))
            .min(usize::from(u16::MAX)) as u16;
    }
    let selection = app
        .transcript_selection
        .filter(|_| selectable)
        .and_then(|selection| {
            if selection.source.iter().all(Option::is_none) {
                return Some(selection);
            }
            let projected = rendered.and_then(|rendered| {
                rendered.project_selection(
                    &app.transcript,
                    selection,
                    lines.prefix.len(),
                    window
                        .viewport_offset
                        .0
                        .saturating_add(hits.transcript.left_pad),
                )
            });
            hits.transcript.projected_selection = projected;
            projected
        })
        .map(|mut selection| {
            // Mouse hits use screen columns, but the highlight is painted inside the viewport.
            for cell in [&mut selection.anchor, &mut selection.cursor] {
                cell.column = cell.column.saturating_sub(window.viewport_offset.0);
            }
            selection
        });
    hits.selection_expired = app.transcript_selection.is_some() && selection.is_none();
    hits.document_rows = total;
    // Only an open search and a live selection read the document text. The cached rows already
    // carry theirs, so the frame reports the search's copy and keeps the selection's copy beside
    // the window geometry, which is what a copy reads.
    if app.search.is_some() || selection.is_some() || app.debug_log_pending {
        let text = TranscriptText::from_lines(lines);
        if app.search.is_some() || app.debug_log_pending {
            hits.transcript_text = Some(text.clone());
        }
        if selection.is_some() {
            hits.transcript.document = Some(text);
        }
    }
    // The open search highlights the columns each occurrence covers, with the current one
    // strongest. The rows are restyled on the way to the screen only; the cached lines keep their
    // spans.
    let search_highlights = app
        .search
        .as_ref()
        .filter(|search| !search.matches.is_empty())
        .map(|search| visible_search_highlights(search, start, end));
    let mut search_highlight = 0usize;
    if let Some(rendered) = rendered {
        // A prompt jump walks the whole document, not just the rows this window painted, so a
        // prompt above or below the window is still reachable. The band paints every row of a
        // user message, and only the row that opens a run of band rows is a prompt start, which
        // the cache records once per rebuild instead of this frame scanning the rows again.
        for prompt_line in rendered.user_prompt_lines() {
            hits.user_prompts.push(lines.document_line(*prompt_line));
        }
        for (detail_id, line) in rendered.tool_detail_lines() {
            let line = lines.document_line(*line);
            if line >= start && line < end {
                let row = transcript_start.saturating_add(line.saturating_sub(start));
                hits.tool_details
                    .push((*detail_id, row.min(usize::from(u16::MAX)) as u16));
            }
        }
        for (run, line) in rendered.thinking_hit_lines() {
            let line = lines.document_line(*line);
            if line >= start && line < end {
                let row = transcript_start.saturating_add(line.saturating_sub(start));
                hits.thinking_runs
                    .push((*run, row.min(usize::from(u16::MAX)) as u16));
            }
        }
        let prefix = lines.prefix.len();
        for span in
            rendered.tool_card_spans(start.saturating_sub(prefix), end.saturating_sub(prefix))
        {
            let first = lines.document_line(span.first_line);
            let last = first + span.rows - 1;
            let (visible_first, visible_last) = (first.max(start), last.min(end.saturating_sub(1)));
            if visible_first > visible_last {
                continue;
            }
            let screen = |line: usize| {
                transcript_start
                    .saturating_add(line - start)
                    .min(usize::from(u16::MAX)) as u16
            };
            // The card's frame spans the width its top border paints; the scrollbar is the last
            // column of it and the text starts after the `│ ` rail.
            let card_width = text::line_width(lines.line(first));
            if let Some(preview) = app
                .transcript
                .tool_details
                .get(&span.id)
                .and_then(crate::html_preview::preview_info)
            {
                let url = format!("{}{}", crate::html_preview::LINK_PREFIX, preview.id);
                let start_col = u16::try_from(left_pad).unwrap_or(u16::MAX);
                let end_col = u16::try_from(left_pad + card_width.saturating_sub(1))
                    .unwrap_or(u16::MAX)
                    .min(column_width_u16.saturating_sub(1));
                hits.hyperlinks
                    .extend((visible_first..=visible_last).map(|line| HyperlinkHit {
                        row: screen(line),
                        start_col,
                        end_col,
                        url: url.clone(),
                    }));
            }
            let viewport = span.viewport.map(|geometry| CardViewportHit {
                geometry,
                body_top: transcript_start as isize + (first + 1) as isize - start as isize,
                rail_column: u16::try_from(left_pad + card_width.saturating_sub(1))
                    .unwrap_or(u16::MAX),
                text_column: u16::try_from(left_pad + 2).unwrap_or(u16::MAX),
                text_width: card_width.saturating_sub(widgets::text::FRAME_COLUMNS),
            });
            hits.tool_cards.push(ToolCardHit {
                id: span.id,
                first_row: screen(visible_first),
                last_row: screen(visible_last),
                title_row: (first >= start).then(|| screen(first)),
                title_offset: (first >= start).then(|| first - start),
                scrollable: span.scrollable,
                viewport,
            });
        }
        for (card, line) in rendered.summary_card_hit_lines() {
            let line = lines.document_line(*line);
            if line >= start && line < end {
                let row = transcript_start.saturating_add(line.saturating_sub(start));
                hits.summary_cards
                    .push((*card, row.min(usize::from(u16::MAX)) as u16));
            }
        }
    }
    // The selection made inside a card's viewport, with where that viewport sits on screen.
    let card_selection = app.card_selection.and_then(|selection| {
        hits.tool_cards
            .iter()
            .find(|hit| hit.id == selection.id)
            .and_then(|hit| hit.viewport)
            .map(|viewport| (selection, viewport))
    });
    let visible = end.saturating_sub(start).min(output_rows);
    if selectable && end < total && visible > 0 {
        hits.jump_to_latest_row = Some(transcript_start + visible - 1);
    }
    let mut row = 0;
    let mut image_area = None;
    while row < visible {
        if let Some(cell_size) = window.image_cell_size
            && let Some(preview) = visible_image_preview(lines, start + row, visible - row)
            && let Some(raster) = app.transcript.raster(preview.raster_index)
        {
            let area = Rect::new(
                u16::try_from(left_pad + preview.column).unwrap_or(u16::MAX),
                u16::try_from(transcript_start + row).unwrap_or(u16::MAX),
                preview.columns as u16,
                preview.rows as u16,
            );
            if area.right() <= column_width_u16 {
                hits.images.push(ImagePlacement {
                    area,
                    raster,
                    pixel_size: cell_size.pixels(area.width, area.height),
                });
                image_area = Some(area);
            }
        }
        let document_line = start + row;
        let pad = lines.row_pad(document_line, left_pad);
        let mut line = lines.line(document_line).clone();
        if let Some(highlights) = &search_highlights {
            // The highlights carry document columns, so they go on before the row's left pad.
            while search_highlight < highlights.len()
                && highlights[search_highlight].document_row < document_line
            {
                search_highlight += 1;
            }
            let first = search_highlight;
            while search_highlight < highlights.len()
                && highlights[search_highlight].document_row == document_line
            {
                search_highlight += 1;
            }
            let row_highlights = &highlights[first..search_highlight];
            if !row_highlights.is_empty() {
                line = highlight_search_match_columns(line, row_highlights);
            }
        }
        // A user message carries an accent bar in its margin on every row of its band, so it
        // stands apart from the agent's text even in a theme that paints no band background. The
        // bar is a frame glyph: a selection never covers it and a copy leaves it out.
        let user_row = pad > 0
            && rendered.is_some_and(|rendered| {
                document_line
                    .checked_sub(lines.prefix.len())
                    .is_some_and(|cached| {
                        cached < rendered.line_count() && rendered.line_is_band(cached)
                    })
            });
        if user_row {
            line.spans.insert(
                0,
                text::span(
                    text::decoration(theme::fg("accent")),
                    format!("{}{}", USER_MESSAGE_BAR, " ".repeat(pad - 1)),
                ),
            );
            text::pad_output_row(&mut line, 0, band_width);
        } else {
            text::pad_output_row(&mut line, pad, band_width);
        }
        let screen_row = transcript_start + row;
        // The copy text is read before the highlight splits the spans, so the frame and wrap
        // markers the spans carry are still whole.
        let copy_row = selectable.then(|| widgets::text::copy_row_text(&line));
        if let Some(selection) = selection
            && let Some((start_column, end_column)) = selection_columns(
                &selection,
                document_line,
                pad,
                usize::from(hits.transcript.width),
            )
        {
            line = highlight_selection_columns(line, start_column, end_column);
        }
        // A selection inside a card's viewport is held in the card body's own rows, so the body
        // row this screen row shows decides what is highlighted, wherever the window scrolled.
        if let Some((selection, viewport)) = card_selection
            && viewport.in_body(screen_row.min(usize::from(u16::MAX)) as u16)
        {
            let body_row = viewport.geometry.start
                + viewport.window_row(screen_row.min(usize::from(u16::MAX)) as u16) as usize;
            if let Some((first, last)) = selection.columns(body_row, viewport.text_width) {
                let column = usize::from(viewport.text_column);
                line = highlight_selection_columns(line, column + first, column + last);
            }
        }
        if selectable {
            let screen_row_u16 = screen_row.min(usize::from(u16::MAX)) as u16;
            line_hyperlink_hits(
                &line,
                screen_row_u16,
                column_width_u16,
                &mut hits.hyperlinks,
            );
            if let Some(rendered) = rendered
                && let Some(cached_line) = document_line.checked_sub(lines.prefix.len())
                && cached_line < rendered.line_count()
            {
                for link in rendered.row_links(cached_line) {
                    crate::hyperlinks::push_hyperlink_hit(
                        &mut hits.hyperlinks,
                        screen_row_u16,
                        pad.saturating_add(link.columns.start),
                        pad.saturating_add(link.columns.end),
                        usize::from(column_width_u16),
                        link.url.clone(),
                    );
                }
            }
            hits.transcript.rows.push(copy_row.unwrap_or_default());
            hits.transcript.row_joins.push(
                rendered
                    .and_then(|rendered| {
                        rendered.row_join(document_line.checked_sub(lines.prefix.len())?)
                    })
                    .map(str::to_owned),
            );
        }
        paint_line(frame, screen_row, line);
        // Preview rows still need the same message framing and hit geometry as text rows.
        if let Some(area) = image_area
            && screen_row < usize::from(area.bottom())
        {
            blank_preview_cells(frame, area, (screen_row - usize::from(area.y)) as u16);
        }
        if let Some(rendered) = rendered
            && let Some(cached_line) = document_line.checked_sub(lines.prefix.len())
            && cached_line < rendered.line_count()
            && rendered.line_is_band(cached_line)
        {
            let first = cached_line == 0 || !rendered.line_is_band(cached_line - 1);
            let last =
                cached_line + 1 >= rendered.line_count() || !rendered.line_is_band(cached_line + 1);
            let mut markers = String::new();
            if first {
                markers.push_str(OSC133_ZONE_START);
            }
            if last {
                markers.push_str(OSC133_ZONE_END);
                markers.push_str(OSC133_ZONE_FINAL);
            }
            if !markers.is_empty() {
                paint::prepend_cell_prefix(
                    frame.buffer_mut(),
                    screen_row.min(usize::from(u16::MAX)) as u16,
                    0,
                    &markers,
                );
            }
        }
        row += 1;
    }
    let scrollbar_column =
        widgets::scrollbar::transcript_column(column_width_u16, app.scrollbar_mode);
    let thumb = widgets::scrollbar::thumb_rows(output_rows, total, start).unwrap_or(0..output_rows);
    let scrollbar = scrollbar_column.map(|column| TranscriptScrollbar {
        column,
        first_row: transcript_start.min(usize::from(u16::MAX)) as u16,
        rows: output_rows.min(usize::from(u16::MAX)) as u16,
        thumb_start: thumb.start.min(usize::from(u16::MAX)) as u16,
        thumb_rows: (thumb.end - thumb.start).min(usize::from(u16::MAX)) as u16,
        max_offset,
        scroll,
    });
    // The pointer resting on the track keeps an `Auto` track on screen, so the geometry exists
    // before the visibility it decides, the way pi reveals a hidden auto track on hover.
    let scrollbar_hovered = scrollbar.is_some_and(|scrollbar| {
        local_pointer(app.pointer, window.viewport_offset)
            .is_some_and(|(column, row)| scrollbar.hovered(column, row))
    });
    let scrollbar_visible = widgets::scrollbar::is_visible(
        app.scrollbar_mode,
        output_rows,
        total,
        Instant::now(),
        app.transcript_scroll_activity,
        app.transcript_scrollbar_drag,
        scrollbar_hovered,
    );
    if let Some(scrollbar) = scrollbar {
        widgets::scrollbar::paint(
            frame.buffer_mut(),
            transcript_start,
            scrollbar.column,
            output_rows,
            total,
            start,
            scrollbar_visible,
            app.transcript_scrollbar_drag,
        );
        // A press on that column drags the track, which scrolls the window this paint follows.
        if scrollbar_visible {
            hits.transcript.scrollbar = Some(scrollbar);
        }
    }
    hits
}

/// The wrap width of the transcript document: the area width minus both output paddings and, in
/// `Always` mode, the column the scrollbar reserves at the right edge.
///
/// `Auto` paints over the last content column instead of reserving one, so it never changes the
/// layout of a document that fits.
pub(crate) fn transcript_output_width(
    area_width: usize,
    output_padding: usize,
    mode: preferences::ScrollbarMode,
) -> usize {
    let scrollbar = usize::from(mode == preferences::ScrollbarMode::Always && area_width > 1);
    area_width
        .saturating_sub(output_padding * 2 + scrollbar)
        .max(1)
}

/// Paint the agents sidebar on the right, under the tab strip, and report where its entries
/// landed. The body scrolls to keep the selected entry in view; the focused panel keeps its last
/// row for the keys it takes, and its border turns the accent color.
fn paint_agents_sidebar(
    frame: &mut Frame,
    app: &App,
    width: u16,
    sidebar_width: u16,
    height: u16,
) -> widgets::agents::SidebarHits {
    let mut hits = widgets::agents::SidebarHits::default();
    if sidebar_width < 8 || height < 4 {
        return hits;
    }
    let area = Rect::new(width - sidebar_width, 1, sidebar_width, height - 1);
    frame.render_widget(ratatui::widgets::Clear, area);
    let border = if app.sidebar_focused {
        theme::fg("accent")
    } else {
        theme::fg("borderMuted")
    };
    let block = ratatui::widgets::Block::default()
        .borders(ratatui::widgets::Borders::ALL)
        .border_type(ratatui::widgets::BorderType::Rounded)
        .border_style(border)
        .title(widgets::agents::sidebar_title(app));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let inner_width = usize::from(inner.width);
    let footer = app
        .sidebar_focused
        .then(|| widgets::agents::sidebar_footer(app, inner_width));
    let body_height = usize::from(inner.height).saturating_sub(usize::from(footer.is_some()));
    let rows = widgets::agents::sidebar_rows(app, inner_width, widgets::agents::now_ms());
    let selected = app.sidebar_focused.then(|| app.selected_agent()).flatten();
    let scroll = widgets::agents::sidebar_scroll(
        app.sidebar_scroll,
        rows.len(),
        body_height,
        widgets::agents::selected_row(&rows, selected.as_ref()),
    );
    let more = body_height > 1 && rows.len() > scroll + body_height;
    let shown = body_height - usize::from(more);
    for (offset, row) in rows.iter().skip(scroll).take(shown).enumerate() {
        let y = inner.y + offset as u16;
        frame.render_widget(
            ratatui::widgets::Paragraph::new(row.line.clone()),
            Rect::new(inner.x, y, inner.width, 1),
        );
        if let Some(key) = &row.key {
            hits.rows.push((y, key.clone()));
            if let Some(column) = row.toggle.and_then(|column| u16::try_from(column).ok()) {
                hits.toggles.push((y, inner.x + column, key.clone()));
            }
        }
    }
    if more {
        let hidden = rows.len() - scroll - shown;
        let note = text::line(vec![text::span(
            theme::fg("dim"),
            format!(
                "{:>width$}",
                format!("↓ {hidden} more "),
                width = inner_width
            ),
        )]);
        frame.render_widget(
            ratatui::widgets::Paragraph::new(note),
            Rect::new(inner.x, inner.y + shown as u16, inner.width, 1),
        );
    }
    if let Some(footer) = footer {
        frame.render_widget(
            ratatui::widgets::Paragraph::new(footer),
            Rect::new(inner.x, inner.y + inner.height - 1, inner.width, 1),
        );
    }
    hits.area = Some(area);
    hits.scroll = scroll;
    hits
}

pub(crate) fn main_column_width(app: &App, outer_width: u16, viewport_width: u16) -> u16 {
    viewport_width - sidebar_width_for_viewport(app, outer_width, viewport_width)
}

/// The agents sidebar's columns: wider on a wide terminal, so an agent's current activity fits
/// on its line, and never more than a third of the viewport.
fn sidebar_width_for_viewport(app: &App, outer_width: u16, viewport_width: u16) -> u16 {
    if !crate::subagent_sidebar_visible(app, outer_width) {
        return 0;
    }
    let preferred = if outer_width >= 160 {
        46
    } else if outer_width >= 130 {
        40
    } else {
        34
    };
    preferred.min(viewport_width / 3)
}

/// Paints the visible transcript window and reports the screen row of every visible tool block and
/// every visible row of a thinking run.
///
/// When `selectable` is set, the painted rows are also reported as the text and geometry a mouse
/// drag selection covers, and a live selection is highlighted with the `selectedBg` token.
///
/// The window's right edge carries the scrollbar while `app`'s mode shows it: `Auto` only for a
/// moment after the rows scroll, `Always` for as long as the window has rows.
pub(crate) fn draw(
    app: &App,
    tabs: &[Tab],
    active_tab: usize,
    frame: &mut Frame,
    image_protocol: ImageProtocol,
) -> DrawnRows {
    let image_cell_size = (image_protocol.is_enabled()
        && (!app.transcript.image_rasters.is_empty()
            || !app.pending_images.is_empty()
            || (app.workspace_root.is_some() && app.transcript.image_previews_enabled)))
        .then(ImageCellSize::detect);
    let area = frame.area();
    let viewport = frame_viewport(app, area);
    if viewport == area {
        return draw_inner(
            app,
            tabs,
            active_tab,
            frame,
            image_cell_size,
            area.width,
            (0, 0),
        );
    }
    {
        let outer = frame.buffer_mut();
        for row in 0..area.height {
            vanora_tui_sdk::paint::blank_row(outer, row);
        }
    }
    let mut inner_terminal = Terminal::new(ratatui::backend::TestBackend::new(
        viewport.width,
        viewport.height,
    ))
    .expect("offscreen viewport");
    let mut rows = {
        let mut inner_frame = inner_terminal.get_frame();
        draw_inner(
            app,
            tabs,
            active_tab,
            &mut inner_frame,
            image_cell_size,
            area.width,
            (viewport.x, viewport.y),
        )
    };
    if let Some(browser) = history_search::visible(app)
        && !crate::trust_prompt::workspace_dialog_open(app)
    {
        browser.offset_hits(viewport.y);
    }
    let inner_buffer = inner_terminal.current_buffer_mut();
    let outer_buffer = frame.buffer_mut();
    for y in 0..viewport.height {
        let out_y = viewport.y + y;
        for x in 0..viewport.width {
            outer_buffer[(viewport.x + x, out_y)] = inner_buffer[(x, y)].clone();
        }
        if viewport.x > 0
            && let Some((prefix, rest)) =
                split_osc133_prefix(outer_buffer[(viewport.x, out_y)].symbol())
        {
            let prefix = prefix.to_owned();
            let rest = rest.to_owned();
            let cell = &mut outer_buffer[(viewport.x, out_y)];
            cell.set_symbol(&rest);
            if !rest.contains('\x1b') {
                cell.set_diff_option(ratatui::buffer::CellDiffOption::default());
            }
            paint::prepend_cell_prefix(outer_buffer, out_y, 0, &prefix);
        }
    }
    rows.offset_by(viewport.x, viewport.y);
    rows
}

fn draw_inner(
    app: &App,
    tabs: &[Tab],
    active_tab: usize,
    frame: &mut Frame,
    image_cell_size: Option<ImageCellSize>,
    outer_width: u16,
    pointer_offset: (u16, u16),
) -> DrawnRows {
    if crate::trust_prompt::draw_workspace_dialog(app, frame, pointer_offset) {
        return DrawnRows::default();
    }
    if let Some(browser) = history_search::visible(app) {
        // The search is the tab's page: the tab strip stays above it, so the tabs a picked match
        // opened are a press or a tab key away.
        let width = usize::from(frame.area().width.max(1));
        let strip = paint_tab_strip(frame, app, tabs, active_tab, width);
        browser.draw(frame, 1);
        paint_flash(frame, app);
        return DrawnRows {
            tabs: strip.tabs,
            new_tab: strip.new_tab,
            history_search: strip.history_search,
            ..DrawnRows::default()
        };
    }
    if hosts::draw_invitation(app, frame) {
        return DrawnRows::default();
    }
    let area = frame.area();
    let (width, height) = (area.width, area.height);
    let sidebar_width = sidebar_width_for_viewport(app, outer_width, width);
    let content_width = width - sidebar_width;
    let sidebar_visible = sidebar_width > 0;
    let safe_width = usize::from(content_width.max(1));
    let safe_height = height.max(1);
    let editing_prompt = matches!(app.state, RunState::Editing | RunState::Running)
        && !widgets::composer::composer_overlay_open(app)
        && !app.show_team;
    let output_padding = output_padding(app);
    let output_width = transcript_output_width(safe_width, output_padding, app.scrollbar_mode);
    let overlay_width = output_width.min(usize::from(u16::MAX)) as u16;
    // The composer's rounded frame fills the main column within the viewport.
    let editor_padding = app.editor_padding_x.min(3);
    let text_slot = composer_text_slot(app, safe_width);
    let editor_left = widgets::composer::FRAME_LEFT_WIDTH + editor_padding;
    let prompt_input_width = prompt_input_width(app, safe_width);
    let interaction_label_width = display_width("? ");
    let interaction_input_width = text_slot.saturating_sub(interaction_label_width + 1).max(1);
    let prompt_layout =
        editing_prompt.then(|| layout_prompt_input(&app.prompt, app.cursor, prompt_input_width));
    let interaction_layout = (app.state == RunState::AwaitingInteraction
        && !widgets::composer::composer_overlay_open(app)
        && app
            .current_interaction()
            .is_some_and(|request| matches!(request.kind(), InteractionKind::Question { .. })))
    .then(|| {
        layout_prompt_input(
            &app.interaction_input,
            app.interaction_cursor,
            interaction_input_width,
        )
    });
    let now = Instant::now();
    let (band_rows, bottom_border_rows, working_rows) = status_rows_for_height(safe_height);
    let status_width = if working_rows > 0 { safe_width } else { 0 };
    let (working_line, status_details) =
        widgets::status_line::working_row_layout(app, status_width, now);
    let tip_line = (working_rows > 0 && safe_height >= 14)
        .then(|| widgets::tips::working_tip_row(app, safe_width, now))
        .flatten();
    let tip_rows = usize::from(tip_line.is_some());
    // The queued-message area sits above the working row, so its rows come out of the dock
    // the same way the input and autocomplete rows do.
    let panel_minimum = if app.login.is_some() || app.current_interaction().is_some() {
        2
    } else {
        0
    };
    let pending_room = usize::from(safe_height).saturating_sub(
        3 + band_rows + bottom_border_rows + working_rows + tip_rows + panel_minimum,
    );
    let (pending_lines, queue_details) = widgets::composer::pending_layout(
        app,
        &app.remote_queue_steering,
        &app.remote_queue_follow_up,
        safe_width,
        pending_room,
    );
    let pending_rows = pending_lines.len();
    // Nothing sits below the composer's bottom border but its autocomplete menu.
    let footer_start_row = usize::from(safe_height);
    // The dock's fixed rows: the pinned tab strip, the working row, the composer's top and bottom
    // borders, and the queued messages. The transcript keeps at least one row above them, so the
    // input and the autocomplete menu grow out of what is left.
    let max_editor_content = usize::from(safe_height)
        .saturating_sub(
            1 + band_rows + bottom_border_rows + working_rows + tip_rows + pending_rows + 1,
        )
        .max(1);
    let max_input_rows = (usize::from(safe_height) * 3 / 10).max(5);
    let requested_input_rows = prompt_layout
        .as_ref()
        .or(interaction_layout.as_ref())
        .map_or(1, |layout| layout.lines.len());
    let input_rows = requested_input_rows
        .min(max_input_rows)
        .min(max_editor_content);
    let prompt_scroll = prompt_layout.as_ref().map_or(0, |layout| {
        layout
            .cursor_row
            .saturating_sub(input_rows.saturating_sub(1))
    });
    let requested_autocomplete_rows = if editing_prompt {
        widgets::composer::autocomplete_height(app)
    } else {
        0
    };
    let spare_editor_rows = max_editor_content.saturating_sub(input_rows);
    let has_attachments = editing_prompt && !app.pending_images.is_empty();
    let attachment_label_rows =
        usize::from(has_attachments && !app.prompt.is_empty() && spare_editor_rows > 0);
    let autocomplete_rows =
        requested_autocomplete_rows.min(spare_editor_rows - attachment_label_rows);
    let (attachment_previews, mut image_placements) = if let Some(cell_size) = image_cell_size
        && has_attachments
    {
        widgets::composer::attachment_previews(
            app,
            text_slot,
            spare_editor_rows - attachment_label_rows - autocomplete_rows,
            cell_size,
        )
    } else {
        if app.pending_images.is_empty() {
            app.pending_image_previews.borrow_mut().for_images(&[]);
        }
        (Vec::new(), Vec::new())
    };
    // The autocomplete menu grows below the composer's bottom border. The dock still owns those
    // rows, so the framed editor and the menu move up together.
    let autocomplete_start_row = footer_start_row.saturating_sub(autocomplete_rows);
    let bottom_border_row = autocomplete_start_row.saturating_sub(bottom_border_rows);
    let editor_content_start = bottom_border_row.saturating_sub(input_rows);
    let attachment_labels_row = editor_content_start.saturating_sub(attachment_label_rows);
    let attachment_preview_start = attachment_labels_row.saturating_sub(attachment_previews.len());
    let band_row = attachment_preview_start.saturating_sub(band_rows);
    let tip_row = band_row.saturating_sub(tip_rows);
    let working_row = tip_row.saturating_sub(working_rows);
    // The interaction panel owns rows above the working row, so an ask or a permission prompt
    // never takes the row the answer is typed on. It leaves the tab strip, one transcript row and
    // the queued messages their rows, and folds to its compact form when they would not fit.
    let (interaction_rows_, interaction_details) = widgets::composer::interaction_layout(
        app,
        safe_width,
        working_row.saturating_sub(2 + pending_rows),
    );
    let interaction_hint_rows = interaction_rows_.len();
    let hint_row = working_row.saturating_sub(interaction_hint_rows);
    let pending_start_row = hint_row.saturating_sub(pending_rows);
    // The prompt rows the frame paints, reported so a press can map its cell back to the prompt.
    let prompt_input = prompt_layout.as_ref().map(|_| EditorInputHit {
        first_row: editor_content_start.min(usize::from(u16::MAX)) as u16,
        rows: input_rows,
        padding: editor_left,
        width: prompt_input_width,
        scroll: prompt_scroll,
    });
    // The agent page also says where each of its entries lies, for the keys and the mouse.
    let mut agent_page_entries = None;
    let mut agent_diagnostics = String::new();
    let base_lines = if let Some(panel) = &app.durable_panel {
        Some(render_durable_panel(panel))
    } else if let Some(panel) = app.access_panel.as_ref() {
        Some(render_access_panel(panel))
    } else if let Some(key) = app.agent_view.as_ref() {
        let page =
            widgets::agent_page::agent_page(app, key, output_width, widgets::agents::now_ms());
        agent_page_entries = Some(page.entries);
        agent_diagnostics = page.diagnostics;
        Some(page.lines)
    } else if app.sidebar_focused && !sidebar_visible {
        // A terminal too narrow for the sidebar shows its list as the page, so the keys it takes
        // act on what the reader sees.
        Some(widgets::agents::agents_page(
            app,
            output_width,
            widgets::agents::now_ms(),
        ))
    } else {
        None
    };
    // An open access or durable panel takes precedence over the TODO panel; input handling keeps
    // both combinations unreachable today.
    let todos_body = app.show_todos && app.durable_panel.is_none();
    let info_body = app.show_info_page && app.durable_panel.is_none() && !todos_body;
    let team_body = app.show_team && app.durable_panel.is_none();
    // The tab strip is the only pinned row. Everything between it and the dock is one document
    // that scrolls, so the header rows and the progress summary scroll away with the history.
    let transcript_start = 1usize;
    // An open picker or login panel is docked above the queued messages and the editor instead of
    // being appended to the document, so scrolling the history cannot carry it off the screen.
    // The rows come out of the transcript window, which keeps at least one row of history.
    let (dock_overlay, dock_picker_rows, fork_details) =
        if base_lines.is_none() && !todos_body && !info_body {
            let dock_room = pending_start_row.saturating_sub(transcript_start + 1);
            let details = widgets::overlays::fork_message_details(app, overlay_width);
            let dock_room = if details.is_empty() {
                dock_room
            } else {
                dock_room.div_ceil(2).max(3).min(dock_room)
            };
            // The dock shares the composer's edges. Only the transcript needs output padding
            // and space for its scrollbar.
            let (dock, hits) =
                widgets::overlays::transcript_dock(app, content_width, safe_width, dock_room);
            (dock, hits, details)
        } else {
            (
                Vec::new(),
                widgets::overlays::DockPickerRows::default(),
                Vec::new(),
            )
        };
    // The agent's goal and plan are pinned under the transcript while the conversation shows, so
    // the goal's lifecycle state and the plan's steps stay in view instead of scrolling away with
    // the history. A docked picker takes their rows while it is open, and they keep the transcript
    // a few rows, folding or giving way when the terminal has no room for them.
    let transcript_body = base_lines.is_none() && !todos_body && !info_body && !team_body;
    // A `/btw` card sits closest to the editor it was asked from, under the plan, and leaves the
    // transcript the same few rows; an answer taller than two fifths of the screen scrolls.
    let side_question_lines = if transcript_body && dock_overlay.is_empty() {
        let room =
            pending_start_row.saturating_sub(transcript_start + MIN_TRANSCRIPT_ROWS_UNDER_PROGRESS);
        let cap = (usize::from(safe_height) * 2 / 5).max(2);
        widgets::side_question::side_question_dock(app, output_width, room.min(cap))
    } else {
        Vec::new()
    };
    let side_question_rows = side_question_lines.len();
    let side_question_start_row = pending_start_row.saturating_sub(side_question_rows);
    // The goal's rule opens the dock: its lifecycle state decides whether the runtime keeps
    // working on its own, so it keeps its row before the plan's steps get theirs.
    let goal_line = (transcript_body
        && dock_overlay.is_empty()
        && side_question_start_row > transcript_start + MIN_TRANSCRIPT_ROWS_UNDER_PROGRESS)
        .then(|| widgets::progress::goal_dock(app, output_width))
        .flatten();
    let goal_rows = usize::from(goal_line.is_some());
    let plan_lines = if transcript_body && dock_overlay.is_empty() {
        let room = side_question_start_row
            .saturating_sub(goal_rows + transcript_start + MIN_TRANSCRIPT_ROWS_UNDER_PROGRESS);
        let cap = (usize::from(safe_height) / 4).max(1);
        widgets::plan::plan_dock(app, output_width, room.min(cap))
    } else {
        Vec::new()
    };
    let plan_rows = plan_lines.len();
    let plan_start_row = side_question_start_row.saturating_sub(plan_rows);
    let goal_start_row = plan_start_row.saturating_sub(goal_rows);
    let dock_overlay_rows = dock_overlay
        .len()
        .min(goal_start_row.saturating_sub(transcript_start + 1));
    let dock_overlay_start_row = goal_start_row.saturating_sub(dock_overlay_rows);
    // The picker rows are the rows this frame paints, so a press only hits a row that is on
    // screen and a closed picker leaves no hits behind.
    let picker_hits = dock_picker_rows.screen_hits(dock_overlay_start_row, dock_overlay_rows);
    // The transcript runs down to the row above the docked panel or the queued messages; the working
    // row and the status band follow them directly.
    let chat_bottom_row = dock_overlay_start_row.saturating_sub(1);
    let TabStripHits {
        tabs: tab_hits,
        new_tab,
        history_search,
    } = paint_tab_strip(frame, app, tabs, active_tab, safe_width);
    let document_prefix = document_opening(app, output_width);
    // The transcript owns the rows between the tab strip and the dock.
    let output_rows = chat_bottom_row
        .saturating_add(1)
        .saturating_sub(transcript_start)
        .max(1);

    let with_dock_details = |mut content: Vec<Line<'static>>| {
        if !status_details.is_empty() {
            content.push(text::line(Vec::new()));
            content.extend_from_slice(&status_details);
        }
        content.extend_from_slice(&queue_details);
        content.extend_from_slice(&fork_details);
        content.extend_from_slice(&interaction_details);
        content
    };
    let wrap_dock_document =
        |content| widgets::text::wrap_lines(&with_dock_details(content), output_width);
    let mut agent_page_frame = None;
    let hits = if let Some(base_lines) = base_lines {
        let mut content = base_lines;
        let overlay = widgets::overlays::transcript_overlay(app, overlay_width);
        widgets::text::append_rows(&mut content, &overlay);
        let prefix_rows = document_prefix.len();
        let lines = TranscriptLines::from_text(document_prefix, wrap_dock_document(content));
        if let Some(entries) = agent_page_entries {
            agent_page_frame = Some(crate::AgentPageFrame {
                view: app.agent_view.clone(),
                total: lines.line_count(),
                rows: output_rows,
                first_screen_row: u16::try_from(transcript_start).unwrap_or(u16::MAX),
                entries: entries
                    .into_iter()
                    .map(|(entry, start, end)| (entry, start + prefix_rows, end + prefix_rows))
                    .collect(),
            });
        }
        draw_transcript_lines(
            frame,
            app,
            &lines,
            None,
            TranscriptWindow {
                start_row: transcript_start,
                rows: output_rows,
                left_pad: output_padding,
                image_cell_size,
                selectable: false,
                outer_width: Some(outer_width),
                viewport_offset: pointer_offset,
            },
        )
    } else if team_body {
        let lines = TranscriptLines::from_text(
            document_prefix,
            wrap_dock_document(crate::render_team_panel(app)),
        );
        draw_transcript_lines(
            frame,
            app,
            &lines,
            None,
            TranscriptWindow {
                start_row: transcript_start,
                rows: output_rows,
                left_pad: output_padding,
                image_cell_size,
                selectable: false,
                outer_width: Some(outer_width),
                viewport_offset: pointer_offset,
            },
        )
    } else if todos_body {
        let lines = TranscriptLines::from_text(
            document_prefix,
            wrap_dock_document(render_todos_panel(app)),
        );
        draw_transcript_lines(
            frame,
            app,
            &lines,
            None,
            TranscriptWindow {
                start_row: transcript_start,
                rows: output_rows,
                left_pad: output_padding,
                image_cell_size,
                selectable: false,
                outer_width: Some(outer_width),
                viewport_offset: pointer_offset,
            },
        )
    } else if info_body {
        // A page stands on its own: the transcript's welcome block and progress summary stay with
        // the transcript, and the page opens one row below the tab strip.
        let lines = TranscriptLines::from_text(
            vec![widgets::text::line(Vec::new())],
            wrap_dock_document(render_session_panel(app, output_width)),
        );
        draw_transcript_lines(
            frame,
            app,
            &lines,
            None,
            TranscriptWindow {
                start_row: transcript_start,
                rows: output_rows,
                left_pad: output_padding,
                image_cell_size,
                selectable: false,
                outer_width: Some(outer_width),
                viewport_offset: pointer_offset,
            },
        )
    } else {
        let overlay = with_dock_details(Vec::new());
        draw_conversation(
            frame,
            app,
            document_prefix,
            overlay_lines(&overlay, output_width),
            output_width,
            TranscriptWindow {
                start_row: transcript_start,
                rows: output_rows,
                left_pad: output_padding,
                image_cell_size,
                selectable: !app.transcript_overlay_blocks_selection(),
                outer_width: Some(outer_width),
                viewport_offset: pointer_offset,
            },
        )
    };
    // The jump-to-latest label and the search box sit over the window, as in every conversation
    // view; see `conversation::finish_frame`.
    let mut conversation = conversation::finish_frame(
        frame,
        app,
        hits,
        output_padding,
        output_width,
        safe_width,
        output_rows,
        pointer_offset,
    );

    // The dock clips an open picker from the bottom: a panel taller than the rows left above the
    // editor keeps its first rows instead of painting over the footer.
    for (offset, line) in dock_overlay
        .iter()
        .take(dock_overlay_rows)
        .cloned()
        .enumerate()
    {
        let row = dock_overlay_start_row.saturating_add(offset);
        line_hyperlink_hits(
            &line,
            row as u16,
            content_width,
            &mut conversation.hyperlinks,
        );
        paint_line(frame, row, line);
    }
    for (offset, line) in goal_line.into_iter().enumerate() {
        let mut line = line;
        if output_padding > 0 {
            line.spans
                .insert(0, text::span(Style::default(), " ".repeat(output_padding)));
        }
        let row = goal_start_row.saturating_add(offset);
        line_hyperlink_hits(
            &line,
            row as u16,
            content_width,
            &mut conversation.hyperlinks,
        );
        paint_line(frame, row, line);
    }
    for (offset, line) in plan_lines.into_iter().enumerate() {
        let mut line = line;
        if output_padding > 0 {
            line.spans
                .insert(0, text::span(Style::default(), " ".repeat(output_padding)));
        }
        let row = plan_start_row.saturating_add(offset);
        line_hyperlink_hits(
            &line,
            row as u16,
            content_width,
            &mut conversation.hyperlinks,
        );
        paint_line(frame, row, line);
    }
    for (offset, line) in side_question_lines.into_iter().enumerate() {
        let mut line = line;
        if output_padding > 0 {
            line.spans
                .insert(0, text::span(Style::default(), " ".repeat(output_padding)));
        }
        let row = side_question_start_row.saturating_add(offset);
        line_hyperlink_hits(
            &line,
            row as u16,
            content_width,
            &mut conversation.hyperlinks,
        );
        paint_line(frame, row, line);
    }
    for (offset, line) in pending_lines.into_iter().enumerate() {
        paint_line(frame, pending_start_row.saturating_add(offset), line);
    }

    for (offset, line) in interaction_rows_.into_iter().enumerate() {
        paint_line(frame, hint_row.saturating_add(offset), line);
    }
    if working_rows > 0 {
        paint_line(frame, working_row, working_line);
    }
    if let Some(tip_line) = tip_line {
        paint_line(frame, tip_row, tip_line);
    }
    let mut band_hits = None;
    if band_rows > 0 {
        let tab = tabs.get(active_tab);
        let band = widgets::status_line::status_band_layout(
            app,
            &widgets::status_line::BandContext {
                root: tab.and_then(|tab| tab.autocomplete_root.as_deref()),
                git_branch: tab.and_then(|tab| tab.git_branch.as_deref()),
                sidebar_visible,
                working_row: working_rows > 0,
            },
            safe_width,
        );
        let row = band_row.min(usize::from(u16::MAX)) as u16;
        band_hits = Some((row, band.hits));
        paint_line(frame, band_row, band.line);
    }

    for (offset, line) in attachment_previews.iter().enumerate() {
        paint_line(
            frame,
            attachment_preview_start + offset,
            widgets::composer::frame_body_line(
                app,
                line.clone(),
                safe_width,
                editor_padding,
                false,
            ),
        );
    }
    if image_cell_size.is_some() {
        for placement in &mut image_placements {
            placement.area.x += editor_left as u16;
            placement.area.y += attachment_preview_start as u16;
            for offset in 0..placement.area.height {
                blank_preview_cells(frame, placement.area, offset);
            }
        }
        conversation.images.extend(image_placements);
    }
    if attachment_label_rows != 0 {
        paint_line(
            frame,
            attachment_labels_row,
            widgets::composer::frame_body_line(
                app,
                widgets::composer::attachment_labels(app, text_slot, false),
                safe_width,
                editor_padding,
                false,
            ),
        );
    }
    let input_rows_painted = if let Some(hint) = widgets::composer::hint_row(app) {
        Some((vec![hint], None, 0))
    } else {
        match app.state {
            RunState::Editing | RunState::Running => prompt_layout.as_ref().map(|layout| {
                let rows = if app.prompt.is_empty() && app.prompt_selection.is_none() {
                    if has_attachments {
                        vec![widgets::composer::attachment_labels(app, text_slot, true)]
                    } else {
                        vec![widgets::composer::placeholder_row(app, text_slot)]
                    }
                } else {
                    let selection = app
                        .prompt_selection
                        .as_ref()
                        .map(|selection| (app.prompt.as_str(), selection));
                    widgets::composer::prompt_rows(layout, input_rows, text_slot, selection)
                };
                (
                    rows,
                    Some((prompt_scroll, input_rows, layout.lines.len())),
                    editor_padding,
                )
            }),
            RunState::AwaitingInteraction => interaction_layout.as_ref().map(|layout| {
                let scroll = layout
                    .cursor_row
                    .saturating_sub(input_rows.saturating_sub(1));
                (
                    widgets::composer::interaction_rows(layout, input_rows, text_slot),
                    Some((scroll, input_rows, layout.lines.len())),
                    editor_padding,
                )
            }),
            _ => None,
        }
    };
    // The cell the block cursor covers: the frame rail and padding, the question's `? ` label,
    // then the cursor's column, on the row of the cursor's line within the scrolled input rows. A
    // hint in place of the input takes no typing and has no caret.
    let caret = input_rows_painted
        .as_ref()
        .filter(|_| {
            app.search.is_none()
                && !widgets::composer::composer_unfocused(app)
                && widgets::composer::hint_row(app).is_none()
        })
        .and_then(|_| match app.state {
            RunState::Editing | RunState::Running => prompt_layout
                .as_ref()
                .map(|layout| (layout.cursor_column, layout.cursor_row, prompt_scroll, 0)),
            RunState::AwaitingInteraction => interaction_layout.as_ref().map(|layout| {
                let scroll = layout
                    .cursor_row
                    .saturating_sub(input_rows.saturating_sub(1));
                (
                    layout.cursor_column,
                    layout.cursor_row,
                    scroll,
                    interaction_label_width,
                )
            }),
            _ => None,
        })
        .and_then(|(cursor_column, cursor_row, scroll, label)| {
            let row = cursor_row
                .checked_sub(scroll)
                .filter(|row| *row < input_rows)?;
            Some((
                u16::try_from(editor_left + label + cursor_column).ok()?,
                u16::try_from(editor_content_start + row).ok()?,
            ))
        });
    let (mut body_rows, composer_scroll, body_padding) = input_rows_painted
        .unwrap_or_else(|| (vec![widgets::text::EMPTY_LINE.clone(); input_rows], None, 0));
    if body_rows.len() < input_rows {
        body_rows.resize(input_rows, widgets::text::EMPTY_LINE.clone());
    }
    let framed_rows =
        widgets::composer::frame_rows(app, body_rows, safe_width, body_padding, composer_scroll);
    for (offset, line) in framed_rows.into_iter().enumerate() {
        paint_line(frame, editor_content_start.saturating_add(offset), line);
    }
    if bottom_border_rows > 0 {
        paint_line(
            frame,
            bottom_border_row,
            widgets::composer::bottom_border(app, safe_width, composer_scroll),
        );
    }
    for (offset, line) in widgets::composer::autocomplete_rows(app, autocomplete_rows, safe_width)
        .into_iter()
        .enumerate()
    {
        paint_line(frame, autocomplete_start_row.saturating_add(offset), line);
    }
    // The candidates a press or the wheel reaches, one screen row each.
    let autocomplete_hits = widgets::composer::autocomplete_window(app, autocomplete_rows)
        .map(|(first, count)| {
            (0..count)
                .filter_map(|offset| {
                    let row = u16::try_from(autocomplete_start_row + offset).ok()?;
                    Some((row, first + offset))
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    // The flash is the last layer, the way pi composites it after every overlay: a copy
    // confirmation stays visible even over an open picker.
    paint_flash(frame, app);
    let sidebar = if sidebar_visible {
        paint_agents_sidebar(frame, app, width, sidebar_width, height)
    } else {
        widgets::agents::SidebarHits::default()
    };
    DrawnRows {
        sidebar,
        agent_page: agent_page_frame,
        agent_diagnostics,
        tabs: tab_hits,
        picker: picker_hits,
        inline_feedback_area: dock_picker_rows.feedback.as_ref().and_then(|range| {
            let end = range.end.min(dock_overlay_rows);
            (range.start < end).then(|| {
                Rect::new(
                    0,
                    (dock_overlay_start_row + range.start) as u16,
                    content_width,
                    (end - range.start) as u16,
                )
            })
        }),
        host_task_tab: dock_picker_rows
            .host_tasks
            .as_ref()
            .filter(|range| range.start < dock_overlay_rows)
            .and_then(|_| tabs.get(active_tab).map(|tab| tab.id)),
        host_task_confirmation: dock_picker_rows
            .host_tasks
            .as_ref()
            .filter(|range| range.end <= dock_overlay_rows && content_width >= 24)
            .and_then(|_| app.host_tasks.confirmation_id())
            .map(str::to_owned),
        request: app
            .current_interaction()
            .filter(|_| interaction_hint_rows > 0)
            .map(UiInteractionRequest::id),
        editor_input: prompt_input,
        caret,
        autocomplete: autocomplete_hits,
        plan_rule: (plan_rows > 0).then(|| plan_start_row.min(usize::from(u16::MAX)) as u16),
        goal_rule: (goal_rows > 0).then(|| goal_start_row.min(usize::from(u16::MAX)) as u16),
        side_question: (side_question_rows > 0).then(|| {
            let first = side_question_start_row.min(usize::from(u16::MAX)) as u16;
            (first, first.saturating_add(side_question_rows as u16 - 1))
        }),
        new_tab,
        history_search,
        band: band_hits,
        ..conversation
    }
}
