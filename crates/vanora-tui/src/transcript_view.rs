//! The painted transcript window: drawn rows, hit testing, selection, scrolling,
//! and row painting.

use super::*;

/// What a painted frame reports: the screen rows its click targets landed on, and the image
/// previews it left for the graphics protocol to draw.
#[derive(Default)]
pub(crate) struct DrawnRows {
    /// Screen row of every visible tool block, with its detail id.
    pub(crate) tool_details: Vec<(u64, u16)>,
    /// Screen row of every visible thinking-run row, with its run index.
    pub(crate) thinking_runs: Vec<(usize, u16)>,
    /// Screen row of every visible summary-card row, with its entry id.
    pub(crate) summary_cards: Vec<(EntryId, u16)>,
    /// The screen rectangle and raster of every visible image preview.
    pub(crate) images: Vec<ImagePlacement>,
    pub(crate) tabs: Vec<TabHit>,
    /// The selectable transcript rows and their geometry, empty when nothing was selectable.
    pub(crate) transcript: TranscriptRows,
    /// The clickable link labels the frame painted, in screen cells.
    pub(crate) hyperlinks: Vec<HyperlinkHit>,
    /// The docked picker rows the frame painted, empty when no picker is open.
    pub(crate) picker: PickerMouseHits,
    pub(crate) host_task_tab: Option<usize>,
    pub(crate) host_task_confirmation: Option<String>,
    /// The request whose panel, or short form, the frame painted above the editor.
    pub(crate) request: Option<u64>,
    /// The prompt input rows the frame painted, so a click maps back to a prompt cell.
    pub(crate) editor_input: Option<EditorInputHit>,
    /// The visible part of the dock's inline diagnostic and its copy hint.
    pub(crate) inline_feedback_area: Option<Rect>,
    pub(crate) feedback: Option<crate::feedback::FeedbackHit>,
    /// The screen cell (column, row) of the editor's caret, the cell its block cursor covers, while
    /// the editor takes typing. The frame loop parks the terminal's own hidden cursor there, where
    /// an input method opens its composition window.
    pub(crate) caret: Option<(u16, u16)>,
    /// The jump-to-latest label the frame composited over the last transcript row.
    pub(crate) jump_to_latest: Option<JumpToLatestHit>,
    /// The navigation buttons the frame painted on the search box's bottom rule.
    pub(crate) search_buttons: SearchButtonHits,
    /// The transcript rows the frame had room for.
    pub(crate) painted_rows: usize,
    /// The document rows the painted transcript rows were cut from.
    pub(crate) document_rows: usize,
    /// The plain text of every transcript document row while an open search reads it; the text the
    /// last frame reported stays current while no search is open.
    pub(crate) transcript_text: Option<TranscriptText>,
    /// The document row that starts each user prompt the frame drew from.
    pub(crate) user_prompt_rows: Vec<usize>,
    /// A selection that a frame had to drop because its window or overlay changed.
    pub(crate) selection_expired: bool,
    /// The scroll offset the frame chose for a moved reading position or a card reveal.
    pub(crate) revealed_scroll: Option<usize>,
    /// The screen rows of every tool card the frame painted.
    pub(crate) tool_cards: Vec<ToolCardHit>,
    /// The screen row of every autocomplete candidate the frame painted, with its index.
    pub(crate) autocomplete: Vec<(u16, usize)>,
    /// The screen row of the pinned goal's rule, which a click opens as `/goal` does.
    pub(crate) goal_rule: Option<u16>,
    /// The screen row of the pinned plan's rule, which a click folds or unfolds.
    pub(crate) plan_rule: Option<u16>,
    /// The first and last screen row of the `/btw` card: a click on its rule closes it, and the
    /// wheel over it scrolls its answer.
    pub(crate) side_question: Option<(u16, u16)>,
    /// The columns of the tab strip's `+`, which opens a new session.
    pub(crate) new_tab: Option<(u16, u16)>,
    /// The columns of the tab strip's local history search button.
    pub(crate) history_search: Option<(u16, u16)>,
    /// The document row `App::pending_search_anchor` lies on, while one is pending.
    pub(crate) anchor_row: Option<usize>,
    /// The status band's row and its click targets: the model, the path, the compaction icon,
    /// the cache rate, the token speed and the plan quota.
    pub(crate) band: Option<(u16, Vec<widgets::status_line::BandHit>)>,
    /// The agents sidebar the frame painted: its panel, the entry on each of its rows, and the
    /// row it scrolled to.
    pub(crate) sidebar: widgets::agents::SidebarHits,
    /// The agent page the frame painted: its rows, its window, and where each entry lies.
    pub(crate) agent_page: Option<crate::AgentPageFrame>,
    pub(crate) agent_diagnostics: String,
    /// The screen row the tab strip painted on.
    pub(crate) tab_strip_row: u16,
}

impl DrawnRows {
    /// The status band target under a press at `row` and `column`.
    pub(crate) fn band_target(
        &self,
        row: u16,
        column: u16,
    ) -> Option<widgets::status_line::BandTarget> {
        self.band
            .as_ref()
            .filter(|(band_row, _)| *band_row == row)
            .and_then(|(_, hits)| widgets::status_line::band_target_at(hits, column))
    }

    /// Shifts every screen-space coordinate in this frame report by `(dx, dy)` after an inset
    /// viewport is blitted onto the full terminal buffer.
    pub(crate) fn offset_by(&mut self, dx: u16, dy: u16) {
        if dx == 0 && dy == 0 {
            return;
        }
        self.tab_strip_row = self.tab_strip_row.saturating_add(dy);
        for (_, row) in &mut self.tool_details {
            *row = row.saturating_add(dy);
        }
        for (_, row) in &mut self.thinking_runs {
            *row = row.saturating_add(dy);
        }
        for (_, row) in &mut self.summary_cards {
            *row = row.saturating_add(dy);
        }
        for image in &mut self.images {
            image.area.x = image.area.x.saturating_add(dx);
            image.area.y = image.area.y.saturating_add(dy);
        }
        for tab in &mut self.tabs {
            tab.start = tab.start.saturating_add(dx);
            tab.end = tab.end.saturating_add(dx);
            tab.close_start = tab.close_start.saturating_add(dx);
            tab.close_end = tab.close_end.saturating_add(dx);
        }
        self.transcript.first_row = self.transcript.first_row.saturating_add(dy);
        self.transcript.viewport_x = self.transcript.viewport_x.saturating_add(dx);
        if dx > 0 && !self.transcript.rows.is_empty() {
            let pad: String = std::iter::repeat_n(text::COPY_DECORATION, usize::from(dx)).collect();
            for row in &mut self.transcript.rows {
                row.insert_str(0, &pad);
            }
        }
        if let Some(scrollbar) = &mut self.transcript.scrollbar {
            scrollbar.column = scrollbar.column.saturating_add(dx);
            scrollbar.first_row = scrollbar.first_row.saturating_add(dy);
        }
        for link in &mut self.hyperlinks {
            link.row = link.row.saturating_add(dy);
            link.start_col = link.start_col.saturating_add(dx);
            link.end_col = link.end_col.saturating_add(dx);
        }
        for panel in &mut self.picker.panels {
            panel.first = panel.first.saturating_add(dy);
            panel.last = panel.last.saturating_add(dy);
        }
        for (row, _) in &mut self.picker.items {
            *row = row.saturating_add(dy);
        }
        if let Some(editor) = &mut self.editor_input {
            editor.first_row = editor.first_row.saturating_add(dy);
            editor.padding = editor.padding.saturating_add(usize::from(dx));
        }
        if let Some(area) = &mut self.inline_feedback_area {
            area.x = area.x.saturating_add(dx);
            area.y = area.y.saturating_add(dy);
        }
        if let Some((column, row)) = &mut self.caret {
            *column = column.saturating_add(dx);
            *row = row.saturating_add(dy);
        }
        if let Some(hit) = &mut self.jump_to_latest {
            hit.row = hit.row.saturating_add(dy);
            hit.column = hit.column.saturating_add(dx);
        }
        self.search_buttons.row = self.search_buttons.row.saturating_add(dy);
        if let Some(span) = &mut self.search_buttons.previous {
            *span = span.start.saturating_add(dx)..span.end.saturating_add(dx);
        }
        if let Some(span) = &mut self.search_buttons.next {
            *span = span.start.saturating_add(dx)..span.end.saturating_add(dx);
        }
        for card in &mut self.tool_cards {
            card.first_row = card.first_row.saturating_add(dy);
            card.last_row = card.last_row.saturating_add(dy);
            if let Some(row) = &mut card.title_row {
                *row = row.saturating_add(dy);
            }
            if let Some(viewport) = &mut card.viewport {
                viewport.body_top += dy as isize;
                viewport.rail_column = viewport.rail_column.saturating_add(dx);
                viewport.text_column = viewport.text_column.saturating_add(dx);
            }
        }
        for (row, _) in &mut self.autocomplete {
            *row = row.saturating_add(dy);
        }
        if let Some(row) = &mut self.plan_rule {
            *row = row.saturating_add(dy);
        }
        if let Some(row) = &mut self.goal_rule {
            *row = row.saturating_add(dy);
        }
        if let Some((first, last)) = &mut self.side_question {
            *first = first.saturating_add(dy);
            *last = last.saturating_add(dy);
        }
        if let Some((start, end)) = &mut self.new_tab {
            *start = start.saturating_add(dx);
            *end = end.saturating_add(dx);
        }
        if let Some((start, end)) = &mut self.history_search {
            *start = start.saturating_add(dx);
            *end = end.saturating_add(dx);
        }
        if let Some((row, hits)) = &mut self.band {
            *row = row.saturating_add(dy);
            for hit in hits {
                hit.start = hit.start.saturating_add(dx);
                hit.end = hit.end.saturating_add(dx);
            }
        }
        if let Some(area) = &mut self.sidebar.area {
            area.x = area.x.saturating_add(dx);
            area.y = area.y.saturating_add(dy);
        }
        for (row, _) in &mut self.sidebar.rows {
            *row = row.saturating_add(dy);
        }
        for (row, column, _) in &mut self.sidebar.toggles {
            *row = row.saturating_add(dy);
            *column = column.saturating_add(dx);
        }
        if let Some(page) = &mut self.agent_page {
            page.first_screen_row = page.first_screen_row.saturating_add(dy);
        }
    }
}

/// The cells of the jump-to-latest label the frame painted, so a press on it scrolls to the end
/// instead of starting a text selection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct JumpToLatestHit {
    pub(crate) row: u16,
    pub(crate) column: u16,
    pub(crate) width: u16,
}

impl JumpToLatestHit {
    /// Whether a press at `mouse` lands on the label.
    pub(crate) fn contains(self, mouse: MouseEvent) -> bool {
        mouse.row == self.row
            && mouse.column >= self.column
            && usize::from(mouse.column)
                < usize::from(self.column).saturating_add(usize::from(self.width))
    }
}

/// The cells of the search box's navigation buttons the frame painted, so a press on one steps the
/// search the way the keys do instead of starting a text selection.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct SearchButtonHits {
    /// The screen row the buttons paint on, which is the box's bottom rule.
    pub(crate) row: u16,
    /// The screen columns the `↑` button covers, `None` when the box had no room for the buttons.
    pub(crate) previous: Option<std::ops::Range<u16>>,
    /// The screen columns the `↓` button covers, `None` when the box had no room for the buttons.
    pub(crate) next: Option<std::ops::Range<u16>>,
}

impl SearchButtonHits {
    /// The button a press at `mouse` lands on.
    pub(crate) fn at(&self, mouse: MouseEvent) -> Option<SearchButton> {
        if mouse.row != self.row {
            return None;
        }
        if self
            .previous
            .as_ref()
            .is_some_and(|span| span.contains(&mouse.column))
        {
            Some(SearchButton::Previous)
        } else if self
            .next
            .as_ref()
            .is_some_and(|span| span.contains(&mouse.column))
        {
            Some(SearchButton::Next)
        } else {
            None
        }
    }
}

/// The prompt input rows the frame painted, with the geometry that maps a click back to a
/// grapheme of the prompt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct EditorInputHit {
    /// Screen row of the first visible input row.
    pub(crate) first_row: u16,
    /// Input rows the frame painted.
    pub(crate) rows: usize,
    /// Blank columns between the editor edge and the input text.
    pub(crate) padding: usize,
    /// Text width of an input row.
    pub(crate) width: usize,
    /// Prompt row painted on `first_row`.
    pub(crate) scroll: usize,
}

impl EditorInputHit {
    /// Whether a press at `mouse` lands on an input cell rather than a border, hint or dock row.
    pub(crate) fn contains(self, mouse: MouseEvent) -> bool {
        mouse.row >= self.first_row
            && usize::from(mouse.row - self.first_row) < self.rows
            && usize::from(mouse.column) >= self.padding
            && usize::from(mouse.column) < self.padding + self.width
    }
}

/// What one transcript paint reports: the click targets, the selectable rows a drag selection can
/// cover, and the image previews it painted.
#[derive(Default)]
pub(crate) struct TranscriptHitRows {
    pub(crate) tool_details: Vec<(u64, u16)>,
    pub(crate) thinking_runs: Vec<(usize, u16)>,
    pub(crate) summary_cards: Vec<(EntryId, u16)>,
    /// Every visible image preview the frame left for the graphics protocol to draw.
    pub(crate) images: Vec<ImagePlacement>,
    /// The selectable transcript rows and their geometry, empty when nothing was selectable.
    pub(crate) transcript: TranscriptRows,
    /// The clickable link labels the paint covered, in screen cells.
    pub(crate) hyperlinks: Vec<HyperlinkHit>,
    /// The document rows the painted window was cut from.
    pub(crate) document_rows: usize,
    /// The last painted row when the transcript is scrolled away from the end.
    pub(crate) jump_to_latest_row: Option<usize>,
    /// The plain text of every document row the paint covered, indexed by document row, reported
    /// while an open search reads it.
    pub(crate) transcript_text: Option<TranscriptText>,
    /// The document row that starts each user prompt, in document order; one entry per run of
    /// consecutive band rows.
    pub(crate) user_prompts: Vec<usize>,
    /// A selection that a frame had to drop because its window or overlay changed.
    pub(crate) selection_expired: bool,
    /// The scroll offset the frame chose for a moved reading position or a card reveal.
    pub(crate) revealed_scroll: Option<usize>,
    /// The screen rows of every tool card the window painted.
    pub(crate) tool_cards: Vec<ToolCardHit>,
    /// The document row `App::pending_search_anchor` lies on, while one is pending.
    pub(crate) anchor_row: Option<usize>,
}

/// The screen rows one tool card covers in a frame, so a press can focus it and the wheel can
/// scroll it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ToolCardHit {
    pub(crate) id: u64,
    pub(crate) first_row: u16,
    pub(crate) last_row: u16,
    /// The row of the card's top border, when it is on screen: a press there still expands it.
    pub(crate) title_row: Option<u16>,
    /// The top border's row counted from the first row of the transcript window, when on screen.
    pub(crate) title_offset: Option<usize>,
    pub(crate) scrollable: bool,
    /// Where the card's viewport sits on screen, when the card is open in one.
    pub(crate) viewport: Option<CardViewportHit>,
}

impl ToolCardHit {
    pub(crate) fn contains(&self, row: u16) -> bool {
        row >= self.first_row && row <= self.last_row
    }
}

/// An open card viewport on screen: where its window of body rows starts, the column its
/// scrollbar runs in, and the columns its text covers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CardViewportHit {
    pub(crate) geometry: crate::widgets::tool_card::ViewportGeometry,
    /// The screen row of the window's first body row; above the screen when the card scrolled
    /// partly off its top.
    pub(crate) body_top: isize,
    /// The screen column the scrollbar runs in.
    pub(crate) rail_column: u16,
    /// The screen column of the body's first text cell.
    pub(crate) text_column: u16,
    /// The columns of body text a row holds.
    pub(crate) text_width: usize,
}

impl CardViewportHit {
    /// The window row `row` is on, counted from the window's first body row; negative above it
    /// and `height` or more below it.
    pub(crate) fn window_row(&self, row: u16) -> isize {
        row as isize - self.body_top
    }

    /// Whether screen row `row` shows one of the window's body rows.
    pub(crate) fn in_body(&self, row: u16) -> bool {
        let window_row = self.window_row(row);
        window_row >= 0 && (window_row as usize) < self.geometry.height
    }

    /// Whether a press at `row`, `column` lands on the scrollbar.
    pub(crate) fn on_scrollbar(&self, row: u16, column: u16) -> bool {
        column == self.rail_column && self.in_body(row)
    }

    /// The body text column screen column `column` is over, clamped to the body's text.
    pub(crate) fn text_column_at(&self, column: u16) -> usize {
        usize::from(column.saturating_sub(self.text_column)).min(self.text_width.saturating_sub(1))
    }
}

/// A text selection made inside a card's viewport, in the coordinates of the card's whole body,
/// so the highlight moves with the text when the window scrolls and a copy reads the rows the
/// window no longer shows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CardSelection {
    pub(crate) id: u64,
    /// The body row and text column the press landed on.
    pub(crate) anchor: (usize, usize),
    /// The body row and text column the drag reached.
    pub(crate) cursor: (usize, usize),
    pub(crate) dragged: bool,
}

impl CardSelection {
    /// The two ends in body order.
    pub(crate) fn ordered(&self) -> ((usize, usize), (usize, usize)) {
        if self.anchor <= self.cursor {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }

    /// The text columns the selection covers on body row `row`, inclusive, when it covers any.
    pub(crate) fn columns(&self, row: usize, text_width: usize) -> Option<(usize, usize)> {
        let ((first_row, first_column), (last_row, last_column)) = self.ordered();
        if row < first_row || row > last_row {
            return None;
        }
        let start = if row == first_row { first_column } else { 0 };
        let end = if row == last_row {
            last_column
        } else {
            text_width.saturating_sub(1)
        };
        (start <= end).then_some((start, end))
    }
}

/// The transcript window one paint covers and the protocol its rows are drawn with.
#[derive(Clone, Copy)]
pub(crate) struct TranscriptWindow {
    /// Screen row the first visible transcript line paints on.
    pub(crate) start_row: usize,
    /// The rows the window may paint.
    pub(crate) rows: usize,
    /// Blank columns the transcript leaves on each side of its rows.
    pub(crate) left_pad: usize,
    /// Cell dimensions when terminal graphics are available.
    pub(crate) image_cell_size: Option<ImageCellSize>,
    /// Whether the painted rows are selectable transcript text.
    pub(crate) selectable: bool,
    /// Outer terminal width when painting inside an inset viewport; `None` uses `frame.area().width`.
    pub(crate) outer_width: Option<u16>,
    /// Outer viewport origin `(x, y)` used to translate `app.pointer` into local viewport cells.
    pub(crate) viewport_offset: (u16, u16),
}

/// One transcript cell in document coordinates: the transcript document row and the display
/// column within that row's text area.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TranscriptCell {
    pub(crate) document_row: usize,
    pub(crate) column: u16,
}

/// A left press on the transcript that a following press counts as a multi-click: the cell it
/// landed on, when it landed, and the clicks a row of presses on that cell has taken.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TranscriptClick {
    pub(crate) cell: TranscriptCell,
    pub(crate) at: Instant,
    pub(crate) count: u8,
}

/// The longest gap between two left presses on one cell that still counts as one multi-click,
/// pi's `DOUBLE_CLICK_INTERVAL_MS`.
pub(crate) const TRANSCRIPT_MULTI_CLICK_INTERVAL: Duration = Duration::from_millis(500);

/// The gap between the one-row scrolls of a drag held past the transcript edge, pi's selection
/// auto-scroll interval.
pub(crate) const TRANSCRIPT_AUTOSCROLL_INTERVAL: Duration = Duration::from_millis(50);

/// Characters that keep two word characters in one double-click selection, so paths, dotted
/// names, identifiers and addresses select whole: pi's `TERMINAL_WORD_SELECTION_JOINERS` plus
/// `'`, `:` and `@`.
pub(crate) const TRANSCRIPT_WORD_JOINERS: &[char] =
    &['/', '-', '+', '\\', '~', '_', '.', '\'', ':', '@'];

/// One grapheme of a transcript row, as a double-click sees it: the display columns it covers and
/// whether it belongs to a selectable word or a word joiner rather than separating them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TranscriptWordSegment {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) selectable: bool,
}

/// A drag selection over the transcript: the press cell and the latest pointer cell, both in
/// document coordinates, so scrolling or streamed output never moves the selected text.
///
/// The selection is painted with the `selectedBg` token and is dropped only when the transcript
/// stops being selectable (an overlay takes the rows away).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TranscriptSelection {
    pub(crate) anchor: TranscriptCell,
    pub(crate) cursor: TranscriptCell,
    /// Set once the pointer moves to a different cell, or right away when a double or triple click
    /// selects a word or row, so a click without movement keeps its tool/thinking toggle
    /// behaviour.
    pub(crate) dragged: bool,
    pub(crate) source: [Option<TranscriptSourcePoint>; 2],
}

impl TranscriptSelection {
    /// The two ends ordered top-to-bottom, left-to-right.
    pub(crate) fn ordered(&self) -> (TranscriptCell, TranscriptCell) {
        if (self.anchor.document_row, self.anchor.column)
            <= (self.cursor.document_row, self.cursor.column)
        {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }
}

/// A screen selection over the prompt input: the grapheme boundaries the press landed on and the
/// pointer dragged to, so the highlighted and copied text follows the editor's own text rather
/// than screen cells.
///
/// The selection lives only while the editor offers it; a key, another press or a scroll drops it
/// before it can address text that moved.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PromptSelection {
    pub(crate) anchor: usize,
    pub(crate) cursor: usize,
    /// Set once the pointer drags, so a press and release without motion stays a plain click that
    /// places the cursor.
    pub(crate) dragged: bool,
}

impl PromptSelection {
    /// A drag includes the grapheme under each endpoint. A point past the last cell of a
    /// line lands on its newline or the end of the prompt and adds no character.
    pub(crate) fn range(&self, graphemes: &[&str]) -> std::ops::Range<usize> {
        let start = self.anchor.min(self.cursor).min(graphemes.len());
        let last = self.anchor.max(self.cursor).min(graphemes.len());
        let end = if !self.dragged {
            start
        } else if last < graphemes.len() && graphemes[last] != "\n" {
            last + 1
        } else {
            last
        };
        start..end
    }
}

/// A transcript drag held past the window edge: which way to scroll and the pointer column the
/// selection edge follows while it does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TranscriptAutoScroll {
    /// `-1` scrolls toward the start of the document, `1` toward its end.
    pub(crate) direction: i8,
    /// Pointer column, clamped to each edge row's text area before it becomes the selection end.
    pub(crate) column: u16,
    /// When the next one-row scroll is due.
    pub(crate) at: Instant,
}

/// Plain text and soft-wrap join metadata captured strictly for the rows covered by an active
/// drag selection, avoiding full-document plain-text extraction on every selection repaint.
pub(crate) enum SelectedDocumentRows {
    OutOfBounds,
    Span {
        first_row: usize,
        rows: Vec<(String, Option<String>)>,
    },
}

impl SelectedDocumentRows {
    pub(crate) fn from_lines(
        lines: &TranscriptLines<'_>,
        selection: &TranscriptSelection,
        total: usize,
    ) -> Self {
        let (first, last) = selection.ordered();
        if total == 0 || last.document_row >= total {
            return Self::OutOfBounds;
        }
        let mut rows = Vec::with_capacity(last.document_row - first.document_row + 1);
        for row in first.document_row..=last.document_row {
            rows.push((text::copy_row_text(&lines.line(row)), lines.row_join(row)));
        }
        Self::Span {
            first_row: first.document_row,
            rows,
        }
    }
}

/// The visible transcript rows of the last painted frame, with the geometry that maps a screen
/// cell back to the text a selection copies.
#[derive(Default)]
pub(crate) struct TranscriptRows {
    /// Screen row of the first entry in `rows`.
    pub(crate) first_row: u16,
    /// Transcript document row that `first_row` shows.
    pub(crate) first_line: usize,
    /// Columns of left output padding before the first text column.
    pub(crate) left_pad: u16,
    /// Outer viewport left inset added in front of every painted row.
    pub(crate) viewport_x: u16,
    /// Text width between the paddings.
    pub(crate) width: u16,
    /// Text of every painted row, escape sequences dropped, indexed from `first_row`.
    pub(crate) rows: Vec<String>,
    /// Whitespace omitted by the layout at soft wraps in the visible rows.
    pub(crate) row_joins: Vec<Option<String>>,
    /// Document rows before the padded body, whose own margins already align them with it; every
    /// other document row carries the window's left pad.
    pub(crate) prefix_rows: usize,
    /// Plain text of the rows covered by the active selection, captured without scanning the
    /// entire document.
    pub(crate) selected_rows: Option<SelectedDocumentRows>,
    /// Source revision of the cached body this window painted.
    pub(crate) source_revision: Option<SourceRevision>,
    pub(crate) projected_selection: Option<TranscriptSelection>,
    pub(crate) reading_source: Option<TranscriptSourcePoint>,
    /// The scrollbar the window drew beside its rows, when a press can drag it.
    pub(crate) scrollbar: Option<TranscriptScrollbar>,
}

/// The scroll state a transcript window follows, so a dragged scrollbar moves the offset that
/// painted it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TranscriptScroll {
    Transcript,
    Todos,
    /// The `/session` page.
    InfoPage,
    Preview,
    Team,
}

impl TranscriptScroll {
    pub(crate) fn offset(self, app: &App) -> usize {
        match self {
            Self::Transcript => app.scroll_from_bottom,
            Self::Todos => app.todos_scroll_from_bottom,
            Self::InfoPage => app.info_page_scroll_from_bottom,
            Self::Preview => app.sidebar_preview_scroll_from_bottom,
            Self::Team => app.team_scroll_from_bottom,
        }
    }

    pub(crate) fn set_offset(self, app: &mut App, rows: usize) {
        match self {
            Self::Transcript => app.set_transcript_scroll(rows),
            Self::Todos => app.todos_scroll_from_bottom = rows,
            Self::InfoPage => app.info_page_scroll_from_bottom = rows,
            Self::Preview => app.sidebar_preview_scroll_from_bottom = rows,
            Self::Team => app.team_scroll_from_bottom = rows,
        }
    }
}

/// The transcript scrollbar the last painted frame drew: the track's screen cells, the document
/// rows it scrolls through, and the scroll offset its window follows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TranscriptScrollbar {
    /// Screen column of the track.
    pub(crate) column: u16,
    /// Screen row of the first track cell.
    pub(crate) first_row: u16,
    /// Track cells, one per row of the transcript window.
    pub(crate) rows: u16,
    /// First track row covered by the thumb, relative to `first_row`.
    pub(crate) thumb_start: u16,
    /// Track rows covered by the thumb.
    pub(crate) thumb_rows: u16,
    /// The furthest window start the track reaches: the document rows below the window.
    pub(crate) max_offset: usize,
    /// The scroll offset the painted window follows.
    pub(crate) scroll: TranscriptScroll,
}

impl TranscriptScrollbar {
    /// Whether a press on screen `row` lands on the track.
    pub(crate) fn contains(&self, row: u16) -> bool {
        row >= self.first_row && usize::from(row - self.first_row) < usize::from(self.rows)
    }

    /// Whether the pointer cell rests on the track, which keeps an `Auto` track on screen.
    pub(crate) fn hovered(&self, column: u16, row: u16) -> bool {
        column == self.column && self.contains(row)
    }

    /// Whether a press on screen `row` lands on the thumb rather than the bare track.
    pub(crate) fn thumb_contains(&self, row: u16) -> bool {
        if !self.contains(row) {
            return false;
        }
        let local = usize::from(row - self.first_row);
        let start = usize::from(self.thumb_start);
        local >= start && local < start + usize::from(self.thumb_rows)
    }

    /// The thumb rows between the pointer and its top, so a drag keeps the grip it started with.
    /// A press on bare track grabs the middle of the thumb, which centres it under the pointer.
    pub(crate) fn grab_offset(&self, row: u16) -> usize {
        if self.thumb_contains(row) {
            usize::from(row - self.first_row - self.thumb_start)
        } else {
            usize::from(self.thumb_rows) / 2
        }
    }

    /// The `scroll_from_bottom` a pointer on screen `row` reaches while holding `grab` thumb rows.
    pub(crate) fn scroll_from_bottom_dragged(&self, row: u16, grab: usize) -> usize {
        let track_rows = usize::from(self.rows);
        let thumb_rows = usize::from(self.thumb_rows);
        let travel = track_rows.saturating_sub(thumb_rows);
        let local =
            usize::from(row.saturating_sub(self.first_row)).min(track_rows.saturating_sub(1));
        let thumb_top = local.saturating_sub(grab).min(travel);
        if travel == 0 {
            return self.max_offset;
        }
        let from_top = thumb_top
            .saturating_mul(self.max_offset)
            .saturating_add(travel / 2)
            / travel;
        self.max_offset
            .saturating_sub(from_top.min(self.max_offset))
    }
}

impl TranscriptRows {
    /// The cell under a press, or `None` when the press lands outside the painted transcript rows.
    pub(crate) fn cell(&self, row: u16, column: u16) -> Option<TranscriptCell> {
        let index = self.window_index_at_row(row)?;
        let document_row = self.first_line + index;
        Some(TranscriptCell {
            document_row,
            column: self.column(document_row, column),
        })
    }

    /// The cell under a drag, clamped to the painted rows and their text columns so a drag past
    /// an edge keeps extending the selection to that edge.
    pub(crate) fn clamped_cell(&self, row: u16, column: u16) -> Option<TranscriptCell> {
        if self.rows.is_empty() {
            return None;
        }
        let last_row = self
            .first_row
            .saturating_add(self.rows.len().saturating_sub(1) as u16);
        let index = usize::from(row.clamp(self.first_row, last_row) - self.first_row);
        let document_row = self.first_line + index;
        Some(TranscriptCell {
            document_row,
            column: self.column(document_row, column),
        })
    }

    /// The index into `rows` of the painted row that starts on screen row `row`.
    fn window_index_at_row(&self, row: u16) -> Option<usize> {
        let index = usize::from(row.checked_sub(self.first_row)?);
        (index < self.rows.len()).then_some(index)
    }

    /// The last screen row the painted window covers.
    pub(crate) fn last_screen_row(&self) -> Option<u16> {
        (!self.rows.is_empty()).then(|| {
            self.first_row
                .saturating_add(self.rows.len().saturating_sub(1) as u16)
        })
    }

    /// The index into `rows` of `document_row`, when the painted window covers it.
    fn window_index(&self, document_row: usize) -> Option<usize> {
        let index = document_row.checked_sub(self.first_line)?;
        (index < self.rows.len()).then_some(index)
    }

    /// The screen row that paints `document_row`, when the painted window covers it.
    pub(crate) fn screen_row(&self, document_row: usize) -> Option<u16> {
        let index = self.window_index(document_row)?;
        Some(self.first_row.saturating_add(u16::try_from(index).ok()?))
    }

    pub(crate) fn column(&self, document_row: usize, column: u16) -> u16 {
        let pad = self.pad_for(document_row);
        column.clamp(pad, pad.saturating_add(self.width.saturating_sub(1)))
    }

    /// The blank columns in front of `document_row`.
    pub(crate) fn pad_for(&self, document_row: usize) -> u16 {
        self.viewport_x
            .saturating_add(if document_row < self.prefix_rows {
                0
            } else {
                self.left_pad
            })
    }

    /// The selected text: each covered document row sliced to the selected columns, trailing
    /// spaces stripped, and the rows joined with newlines.
    ///
    /// The full document text is reported while a selection exists, so a selection that reached
    /// rows outside the painted window still copies from the document. The window rows stand in
    /// for a press and release that both land before the first frame with that selection.
    pub(crate) fn selected_text(&self, selection: &TranscriptSelection) -> Option<String> {
        let selection = self
            .projected_selection
            .as_ref()
            .filter(|projected| {
                projected.source == selection.source && selection.source.iter().any(Option::is_some)
            })
            .unwrap_or(selection);
        match &self.selected_rows {
            Some(SelectedDocumentRows::OutOfBounds) => None,
            Some(SelectedDocumentRows::Span { first_row, rows }) => {
                self.selected_span_text(selection, *first_row, rows)
            }
            None => self.selected_window_text(selection),
        }
    }

    fn selected_span_text(
        &self,
        selection: &TranscriptSelection,
        first_row: usize,
        rows: &[(String, Option<String>)],
    ) -> Option<String> {
        let (first, last) = selection.ordered();
        let mut selected = Vec::with_capacity(last.document_row - first.document_row + 1);
        for document_row in first.document_row..=last.document_row {
            let (text, join) = rows.get(document_row.checked_sub(first_row)?)?;
            let text = text.as_str();
            let pad = usize::from(self.pad_for(document_row));
            let start = if document_row == first.document_row {
                usize::from(first.column)
            } else {
                pad
            };
            let end = if document_row == last.document_row {
                usize::from(last.column)
            } else {
                pad + usize::from(self.width).saturating_sub(1)
            };
            let selected_row = if end < pad {
                String::new()
            } else {
                slice_display_columns(text, start.saturating_sub(pad), end.saturating_sub(pad))
            };
            selected.push((text, selected_row, join.as_deref()));
        }
        Some(text::copied_text_with_joins(selected))
    }

    fn selected_window_text(&self, selection: &TranscriptSelection) -> Option<String> {
        let (first, last) = selection.ordered();
        let first_index = self.window_index(first.document_row)?;
        let last_index = self.window_index(last.document_row)?;
        let last_pad = usize::from(self.pad_for(last.document_row));
        let last_column = last_pad + usize::from(self.width).saturating_sub(1);
        let mut selected = Vec::with_capacity(last_index - first_index + 1);
        for index in first_index..=last_index {
            let start = if index == first_index {
                usize::from(first.column)
            } else {
                usize::from(self.pad_for(self.first_line + index))
            };
            let end = if index == last_index {
                usize::from(last.column)
            } else {
                last_column
            };
            let row = self.rows[index].as_str();
            selected.push((
                row,
                slice_display_columns(row, start, end),
                self.row_joins.get(index).and_then(Option::as_deref),
            ));
        }
        Some(text::copied_text_with_joins(selected))
    }

    /// What a left drag at `mouse` does to the selection: the cell it reaches, or `None` when the
    /// drag repeats the cell the selection already ends on and so paints the same selection.
    pub(crate) fn drag_cell(
        &self,
        selection: &TranscriptSelection,
        mouse: MouseEvent,
    ) -> Option<TranscriptCell> {
        let cell = self.clamped_cell(mouse.row, mouse.column)?;
        (cell != selection.cursor).then_some(cell)
    }

    /// The columns a double click on `cell` selects: the word under the cell, extended through the
    /// joiner characters that keep a path, identifier or address together. Both ends are inclusive
    /// display columns of `cell.document_row`, and a cell past the row's text selects no word.
    pub(crate) fn word_bounds(&self, cell: TranscriptCell) -> Option<(u16, u16)> {
        let text = self.rows.get(self.window_index(cell.document_row)?)?;
        let mut segments: Vec<TranscriptWordSegment> = Vec::new();
        let mut column = 0usize;
        for grapheme in text.graphemes(true) {
            let width = grapheme_width(grapheme);
            segments.push(TranscriptWordSegment {
                start: column,
                end: column + width,
                selectable: is_transcript_word_joiner(grapheme)
                    || prompt_segment_is_word_like(grapheme),
            });
            column += width;
        }
        let clicked = usize::from(cell.column);
        let clicked = segments
            .iter()
            .position(|segment| clicked >= segment.start && clicked < segment.end)?;
        let mut first = clicked;
        while first > 0 && segments[first - 1].selectable && segments[first].selectable {
            first -= 1;
        }
        let mut last = clicked;
        while last + 1 < segments.len()
            && segments[last].selectable
            && segments[last + 1].selectable
        {
            last += 1;
        }
        let start = segments[first].start;
        let end = segments[last].end;
        if start >= end {
            return None;
        }
        Some((u16::try_from(start).ok()?, u16::try_from(end - 1).ok()?))
    }

    /// The columns a triple click on `document_row` selects: everything from the row's left pad
    /// to the last column the window can select, so the copy keeps the row's whole text. Both ends
    /// are inclusive display columns.
    pub(crate) fn line_bounds(&self, document_row: usize) -> Option<(u16, u16)> {
        self.window_index(document_row)?;
        let start = self.pad_for(document_row);
        Some((start, start.saturating_add(self.width.saturating_sub(1))))
    }
}

pub(crate) struct TranscriptLines<'a> {
    pub(crate) prefix: Vec<Line<'static>>,
    pub(crate) cached: Option<&'a RenderedTranscript<'a>>,
    pub(crate) extra: Vec<Line<'static>>,
}

impl<'a> TranscriptLines<'a> {
    pub(crate) fn from_text(prefix: Vec<Line<'static>>, lines: Vec<Line<'static>>) -> Self {
        Self {
            prefix,
            cached: None,
            extra: lines,
        }
    }

    pub(crate) fn with_cached(
        prefix: Vec<Line<'static>>,
        cached: &'a RenderedTranscript<'a>,
        extra: Vec<Line<'static>>,
    ) -> Self {
        Self {
            prefix,
            cached: Some(cached),
            extra,
        }
    }

    pub(crate) fn line_count(&self) -> usize {
        self.prefix.len() + self.cached.map_or(0, RenderedTranscript::line_count) + self.extra.len()
    }

    /// The document row of a cached transcript line, which the rendered transcript reports in its
    /// own line numbers.
    pub(crate) fn document_line(&self, cached_line: usize) -> usize {
        self.prefix.len().saturating_add(cached_line)
    }

    /// The blank columns in front of a document row: the output padding, except for the opening
    /// rows, whose own margins already align them with the padded body.
    pub(crate) fn row_pad(&self, index: usize, left_pad: usize) -> usize {
        if index < self.prefix.len() {
            0
        } else {
            left_pad
        }
    }

    pub(crate) fn line(&self, index: usize) -> RenderedLine<'_> {
        if let Some(line) = self.prefix.get(index) {
            return RenderedLine::Borrowed(line);
        }
        let index = index.saturating_sub(self.prefix.len());
        let cached_lines = self.cached.map_or(0, RenderedTranscript::line_count);
        if let Some(cached) = self.cached
            && index < cached_lines
        {
            return cached.line(index);
        }
        RenderedLine::Borrowed(
            self.extra
                .get(index.saturating_sub(cached_lines))
                .unwrap_or(&widgets::text::EMPTY_LINE),
        )
    }

    pub(crate) fn row_join(&self, index: usize) -> Option<String> {
        let cached_index = index.checked_sub(self.prefix.len())?;
        let cached = self.cached?;
        (cached_index < cached.line_count()).then(|| cached.row_join(cached_index))?
    }
}

/// The plain text of every document row a frame painted, in document order.
///
/// Every row of the document reports its text when the frame is built, so a search reads the text
/// the frame already has instead of walking the transcript again.
#[derive(Clone, Default)]
pub(crate) struct TranscriptText {
    prefix: Vec<String>,
    cached: Arc<PlainRowSnapshot>,
    extra: Vec<String>,
}

impl TranscriptText {
    pub(crate) fn from_lines(lines: &TranscriptLines<'_>) -> Self {
        Self {
            prefix: lines.prefix.iter().map(text::copy_row_text).collect(),
            cached: lines
                .cached
                .map_or_else(Arc::default, RenderedTranscript::plain_rows),
            extra: lines.extra.iter().map(text::copy_row_text).collect(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.prefix.is_empty() && self.cached.len() == 0 && self.extra.is_empty()
    }

    /// Whether `other` holds the same rows, without comparing the whole document.
    ///
    /// The laid-out rows are shared between frames while the layout is unchanged and copied
    /// before any change while another holder still has them, so a holder sharing them holds the
    /// rows of the same layout; the rows around them are few and compared directly.
    pub(crate) fn same_rows(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.cached, &other.cached)
            && self.prefix == other.prefix
            && self.extra == other.extra
    }

    pub(crate) fn common_prefix_rows(&self, other: &Self) -> usize {
        if self.prefix != other.prefix {
            return self
                .prefix
                .iter()
                .zip(&other.prefix)
                .take_while(|(left, right)| left == right)
                .count();
        }
        let cached = if Arc::ptr_eq(&self.cached, &other.cached) {
            self.cached.len()
        } else {
            self.cached.common_prefix(&other.cached)
        };
        let stable = self.prefix.len() + cached;
        if cached != self.cached.len() || cached != other.cached.len() {
            return stable;
        }
        stable
            + self
                .extra
                .iter()
                .zip(&other.extra)
                .take_while(|(left, right)| left == right)
                .count()
    }

    /// Builds the text of a document from its rows, for tests that do not paint a frame.
    #[cfg(test)]
    pub(crate) fn from_rows(rows: Vec<String>) -> Self {
        Self {
            prefix: Vec::new(),
            cached: Arc::default(),
            extra: rows,
        }
    }

    /// The text of every row, for tests that compare the whole document.
    #[cfg(test)]
    pub(crate) fn rows(&self) -> Vec<&str> {
        self.lines().collect()
    }

    /// The text of every row, in document order.
    pub(crate) fn lines(&self) -> impl Iterator<Item = &str> {
        self.prefix
            .iter()
            .map(String::as_str)
            .chain(self.cached.lines())
            .chain(self.extra.iter().map(String::as_str))
    }

    pub(crate) fn lines_from(&self, start: usize) -> impl Iterator<Item = &str> {
        let len = self.prefix.len() + self.cached.len() + self.extra.len();
        (start..len).filter_map(|index| self.line(index))
    }

    /// The text of one document row, or `None` when the document has no such row.
    pub(crate) fn line(&self, index: usize) -> Option<&str> {
        if index < self.prefix.len() {
            return self.prefix.get(index).map(String::as_str);
        }
        let index = index - self.prefix.len();
        if index < self.cached.len() {
            return self.cached.line(index);
        }
        self.extra
            .get(index - self.cached.len())
            .map(String::as_str)
    }
}

/// A complete preview must fit in the transcript window and any card viewport it crosses.
pub(crate) fn visible_image_preview(
    lines: &TranscriptLines<'_>,
    first_line: usize,
    visible_rows: usize,
) -> Option<ImagePreviewRow> {
    let first = image_preview_row(&lines.line(first_line))?;
    if first.offset != 0 || first.rows > visible_rows {
        return None;
    }
    for offset in 1..first.rows {
        if image_preview_row(&lines.line(first_line + offset))
            != Some(ImagePreviewRow { offset, ..first })
        {
            return None;
        }
    }
    Some(first)
}

/// Clear the cells under a raster before the terminal draws it.
pub(crate) fn blank_preview_cells(frame: &mut Frame, area: Rect, offset: u16) {
    let area_frame = frame.area();
    let row = area.y.saturating_add(offset);
    if row >= area_frame.height {
        return;
    }
    let buffer = frame.buffer_mut();
    for column in area.x..area.x.saturating_add(area.width).min(area_frame.width) {
        buffer[(column, row)].reset();
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    #[test]
    fn closing_search_releases_the_document_copy() {
        crate::widgets::init_test_theme();
        let mut tab = crate::widgets::equivalence::test_tab(0, "search", RunState::Editing);
        tab.app.transcript.push_str("Earlier build output\n");
        input::open_transcript_search(&mut tab.app, "build");
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        let mut painted = conversation::PaintedScroll::default();
        let paint = |tab: &mut Tab, terminal: &mut Terminal<_>, painted: &mut _| {
            let mut rows = draw(
                &tab.app,
                std::slice::from_ref(tab),
                0,
                &mut terminal.get_frame(),
                ImageProtocol::Off,
            );
            conversation::after_frame(&mut tab.app, &mut rows, painted);
        };
        paint(&mut tab, &mut terminal, &mut painted);
        assert_eq!(tab.app.search.as_ref().unwrap().matches.len(), 1);
        let document = Arc::downgrade(&tab.app.last_transcript_text.cached);

        handle_key(
            &mut tab.app,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            80,
        );
        paint(&mut tab, &mut terminal, &mut painted);
        assert!(
            document.upgrade().is_none(),
            "the transcript still owns a plain copy of its rendered history"
        );
    }
}
