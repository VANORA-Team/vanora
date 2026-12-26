//! Cached transcript blocks, the parse state and the wrapped transcript layout.

use super::*;
use std::{ops::Range, sync::Weak};
use vanora_tui_sdk::markdown::{RowMapping, SourceSpan};

/// Where the block parser stands relative to the transcript's thinking runs.
///
/// Blocks close on line boundaries, so a run spans several blocks and a re-parse can start in the
/// middle of one; every block keeps the point it started at, the way it keeps its style prefix.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ThinkingParsePoint {
    /// Runs whose start marker the parser has consumed.
    pub(crate) runs: usize,
    /// The run the parser is inside, if any.
    pub(crate) current: Option<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TranscriptBlockKind {
    RawText,
    Markdown,
    Tool(u64),
    /// A streamed tool call the model is still writing or the runtime has not started yet.
    StreamingTool,
    Bash,
    /// The `!` command still running.
    BashLive,
    Thinking,
}

pub(crate) struct CachedToolDetail {
    pub(crate) id: u64,
    pub(crate) revision: u64,
    /// Row offset of the tool rendering inside the owning block's rows.
    pub(crate) line_offset: usize,
    /// The rows the card painted, its trailing blank row included.
    pub(crate) rows: usize,
    /// Whether the collapsed card hides content the reader can focus it to scroll through.
    pub(crate) scrollable: bool,
    /// Where the card's viewport window sits, when the card is open in one.
    pub(crate) viewport: Option<crate::widgets::tool_card::ViewportGeometry>,
}

/// The transcript lines one tool card covers, from its top border to its bottom border.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ToolCardSpan {
    pub(crate) id: u64,
    pub(crate) first_line: usize,
    /// Rows from the top border to the bottom border.
    pub(crate) rows: usize,
    pub(crate) scrollable: bool,
    pub(crate) viewport: Option<crate::widgets::tool_card::ViewportGeometry>,
}

pub(crate) struct CachedBlock {
    pub(crate) text_start: usize,
    pub(crate) text_end: usize,
    pub(crate) kind: TranscriptBlockKind,
    /// The block's logical rows, with the styles its producers gave them.
    pub(crate) content: BlockRows,
    /// `content` wrapped to the render width, with the user message band painted.
    pub(crate) lines: Vec<CachedLine>,
    /// Indexed by visual row when this block has source mappings. Unmapped blocks leave this empty.
    pub(crate) mappings: Vec<Option<WrappedMapping>>,
    /// Clickable link column ranges in visual row order when OSC 8 sequences are omitted.
    pub(crate) links: Vec<vanora_tui_sdk::markdown::Link>,
    /// Whether each of `lines` belongs to the user message band. A logical row's flag covers
    /// every line it wraps into, so this is indexed by wrapped line, not by `content` row.
    pub(crate) line_band: Vec<bool>,
    pub(crate) markdown_before: MarkdownLayout,
    pub(crate) in_markdown_before: bool,
    pub(crate) in_user_message_band_before: bool,
    pub(crate) carried_style_before: CarriedStyle,
    pub(crate) tools: Vec<CachedToolDetail>,
    /// The streamed tool detail and revision this block paints, while the runtime has not started it.
    pub(crate) streaming_tool: Option<(u64, u64)>,
    /// The live bash revision this block paints, when it holds the running `!` command.
    pub(crate) live_bash_revision: u64,
    pub(crate) expanded: bool,
    pub(crate) focused: bool,
    pub(crate) hide_thinking: bool,
    pub(crate) thinking_before: ThinkingParsePoint,
    /// The thinking run this block's rows belong to, when they belong to one.
    pub(crate) thinking_run: Option<usize>,
    /// The summary card whose rows this block belongs to, when they belong to one.
    pub(crate) summary_card_before: Option<EntryId>,
    pub(crate) summary_card: Option<EntryId>,
    /// Whether the block paints a local notice rather than the text at its range.
    pub(crate) notice: bool,
}

/// The block currently being accumulated by the parser. Blocks close on row boundaries, so every
/// block except the last one ends with a newline.
pub(crate) struct OpenBlock {
    pub(crate) text_start: usize,
    pub(crate) text_end: usize,
    pub(crate) kind: TranscriptBlockKind,
    pub(crate) content: BlockRows,
    pub(crate) tools: Vec<CachedToolDetail>,
    pub(crate) streaming_tool: Option<(u64, u64)>,
    pub(crate) live_bash_revision: u64,
    pub(crate) markdown_before: MarkdownLayout,
    pub(crate) in_markdown_before: bool,
    pub(crate) in_user_message_band_before: bool,
    pub(crate) carried_style_before: CarriedStyle,
    pub(crate) thinking_before: ThinkingParsePoint,
    pub(crate) thinking_run: Option<usize>,
    pub(crate) summary_card_before: Option<EntryId>,
    pub(crate) summary_card: Option<EntryId>,
}

/// A row that already fits is painted directly from the logical rows. Only
/// actual wrapping or the user-message band needs an owned visual line.
pub(crate) enum CachedLine {
    Logical(usize),
    Owned(Box<Line<'static>>),
    Empty,
}

/// A painted row is a slice of the mapping already owned by its logical row.
/// Only the visual column translation and new soft wrap are row-specific.
pub(crate) struct WrappedMapping {
    pub(crate) logical_mapping: usize,
    pub(crate) columns: Range<usize>,
    pub(crate) padding: usize,
    pub(crate) join: Option<String>,
}

impl WrappedMapping {
    pub(crate) fn glyph_at(&self, map: &RowMapping, column: usize) -> Option<SourceSpan> {
        let column = self.columns.start + column.checked_sub(self.padding)?;
        if !self.columns.contains(&column) {
            return None;
        }
        let glyph = map.glyph_at(column)?;
        (glyph.columns.end <= self.columns.end).then_some(glyph)
    }

    pub(crate) fn spans<'a>(
        &'a self,
        map: &'a RowMapping,
    ) -> impl DoubleEndedIterator<Item = SourceSpan> + 'a {
        map.spans_in_columns(&self.columns)
            .filter(|span| span.columns.end <= self.columns.end)
    }

    pub(crate) fn visual_column(&self, column: usize) -> usize {
        column.saturating_sub(self.columns.start) + self.padding
    }

    fn join<'a>(&'a self, map: &'a RowMapping) -> Option<&'a str> {
        self.join.as_deref().or_else(|| {
            (self.columns.start == 0)
                .then_some(map.join.as_deref())
                .flatten()
        })
    }
}

impl CachedBlock {
    fn line(&self, index: usize) -> Option<&Line<'static>> {
        match self.lines.get(index)? {
            CachedLine::Logical(row) => self.content.rows.get(*row),
            CachedLine::Owned(line) => Some(line),
            CachedLine::Empty => Some(&widgets::text::EMPTY_LINE),
        }
    }
    pub(crate) fn row_mapping(&self, row: usize) -> Option<(&WrappedMapping, &RowMapping)> {
        let view = self.mappings.get(row)?.as_ref()?;
        Some((view, &self.content.mappings[view.logical_mapping].1))
    }
    /// The block a local notice paints at byte `offset` of the text.
    ///
    /// It covers no text, so the blocks around it keep the ranges the parser gave them, while
    /// preserving the parse checkpoint at `offset` for tail refreshes and region splices.
    pub(crate) fn notice(
        rows: Vec<Line<'static>>,
        offset: usize,
        state: &TranscriptParseState,
        key: &RenderKey,
        is_last: bool,
    ) -> Self {
        let content = BlockRows {
            band: vec![false; rows.len()],
            rows,
            ..BlockRows::default()
        };
        let (lines, line_band, mappings, links) =
            wrap_transcript_block_lines(&content, key.width, is_last);
        Self {
            text_start: offset,
            text_end: offset,
            kind: TranscriptBlockKind::RawText,
            content,
            lines,
            line_band,
            mappings,
            links,
            markdown_before: state.markdown.clone(),
            in_markdown_before: state.in_markdown,
            in_user_message_band_before: state.in_user_message_band,
            carried_style_before: state.carried_style,
            tools: Vec::new(),
            streaming_tool: None,
            live_bash_revision: 0,
            expanded: false,
            focused: false,
            hide_thinking: key.hide_thinking,
            thinking_before: state.thinking,
            thinking_run: None,
            summary_card_before: state.summary_card,
            summary_card: None,
            notice: true,
        }
    }

    /// Re-wraps the block's rows at the current width.
    pub(crate) fn set_lines(&mut self, width: usize, is_last: bool) {
        (self.lines, self.line_band, self.mappings, self.links) =
            wrap_transcript_block_lines(&self.content, width, is_last);
    }
}

impl OpenBlock {
    pub(crate) fn finish(self, key: &RenderKey, is_last: bool) -> CachedBlock {
        let (lines, line_band, mappings, links) =
            wrap_transcript_block_lines(&self.content, key.width, is_last);
        CachedBlock {
            text_start: self.text_start,
            text_end: self.text_end,
            kind: self.kind,
            content: self.content,
            lines,
            line_band,
            mappings,
            links,
            markdown_before: self.markdown_before,
            in_markdown_before: self.in_markdown_before,
            in_user_message_band_before: self.in_user_message_band_before,
            carried_style_before: self.carried_style_before,
            expanded: self.tools.iter().any(|tool| key.is_expanded(tool.id)),
            focused: self.tools.iter().any(|tool| key.focused == Some(tool.id)),
            hide_thinking: key.hide_thinking,
            thinking_before: self.thinking_before,
            thinking_run: self.thinking_run,
            summary_card_before: self.summary_card_before,
            summary_card: self.summary_card,
            tools: self.tools,
            streaming_tool: self.streaming_tool,
            live_bash_revision: self.live_bash_revision,
            notice: false,
        }
    }
}

/// The logical rows one block has accumulated, with the user message band flag of every row.
#[derive(Default)]
pub(crate) struct BlockRows {
    pub(crate) rows: Vec<Line<'static>>,
    /// Source mappings in logical row order, omitting rows without a map.
    pub(crate) mappings: Vec<(usize, RowMapping)>,
    /// Link column ranges in logical row order when OSC 8 sequences are not embedded in `rows`.
    pub(crate) links: Vec<vanora_tui_sdk::markdown::Link>,
    /// Whether the row is inside the user message band.
    pub(crate) band: Vec<bool>,
}

impl BlockRows {
    /// Appends the rows of one parsed atom, continuing the block's open last row.
    ///
    /// The band paints a whole row as soon as any of its text was inside the band, so a row two
    /// atoms share keeps the flag either of them set.
    pub(crate) fn append(&mut self, incoming: Self) {
        if incoming.rows.is_empty() {
            return;
        }
        if self.rows.is_empty() {
            *self = incoming;
            return;
        }
        let continues_row = !self.rows.last().is_some_and(widgets::text::is_blank_row);
        let row_offset = self.rows.len() - usize::from(continues_row);
        let continued_column = if continues_row {
            self.rows.last().map_or(0, widgets::text::line_width)
        } else {
            0
        };
        let mut rows = incoming.rows.into_iter();
        let mut band = incoming.band.into_iter();
        let mut mappings = incoming.mappings.into_iter().peekable();
        if continues_row {
            let last = self.rows.last_mut().expect("a row is open");
            let first = rows.next().expect("there is a row to append");
            if let Some((0, _)) = mappings.peek() {
                let (_, incoming) = mappings.next().expect("the first row is mapped");
                let column = continued_column;
                let bytes = line_text(last).len();
                if self
                    .mappings
                    .last()
                    .is_none_or(|(row, _)| *row != row_offset)
                {
                    self.mappings.push((row_offset, RowMapping::default()));
                }
                let (_, mapping) = self.mappings.last_mut().expect("the open row is mapped");
                for mut span in incoming.columns {
                    span.columns = span.columns.start + column..span.columns.end + column;
                    span.bytes = span.bytes.start + bytes..span.bytes.end + bytes;
                    mapping.push(span);
                }
            }
            last.spans.extend(first.spans.into_iter().map(|mut span| {
                span.style = first.style.patch(span.style);
                span
            }));
            if let Some(flag) = band.next()
                && let Some(last) = self.band.last_mut()
            {
                *last |= flag;
            }
        }
        self.rows.extend(rows);
        self.band.extend(band);
        self.mappings
            .extend(mappings.map(|(row, mapping)| (row_offset + row, mapping)));
        self.links
            .extend(incoming.links.into_iter().map(|mut link| {
                if continues_row && link.row == 0 {
                    link.columns =
                        link.columns.start + continued_column..link.columns.end + continued_column;
                }
                link.row += row_offset;
                link
            }));
    }
}

/// The colours an open theme-style marker carries onto the rows after it.
///
/// The marker emitted an ANSI sequence for the tokens the active theme resolves; a token it could
/// not resolve emitted nothing, so it inherits whatever style is already in force.
#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) struct CarriedStyle {
    pub(crate) foreground: Option<Color>,
    pub(crate) background: Option<Color>,
}

impl CarriedStyle {
    pub(crate) fn of(foreground: &str, background: Option<&str>) -> Self {
        Self {
            foreground: theme::color(foreground),
            background: background.and_then(theme::color),
        }
    }

    pub(crate) fn is_empty(self) -> bool {
        self.foreground.is_none() && self.background.is_none()
    }
}

/// Parse state captured at the start of a block, needed to render that block in isolation.
pub(crate) struct TranscriptBlockStart {
    pub(crate) markdown: MarkdownLayout,
    pub(crate) in_markdown: bool,
    pub(crate) in_user_message_band: bool,
    pub(crate) carried_style: CarriedStyle,
    pub(crate) thinking: ThinkingParsePoint,
    pub(crate) summary_card: Option<EntryId>,
}

/// One parsed fragment of the transcript text: its rows and the tools it carries.
///
/// `rows` are the rows of the fragment's text, so the text is `rows.join("\n")` and a blank last
/// row means the fragment ended with a newline.
pub(crate) struct TranscriptAtom {
    pub(crate) mappings: Vec<(usize, RowMapping)>,
    pub(crate) links: Vec<vanora_tui_sdk::markdown::Link>,
    pub(crate) text_start: usize,
    pub(crate) text_end: usize,
    pub(crate) kind: TranscriptBlockKind,
    pub(crate) rows: Vec<Line<'static>>,
    pub(crate) tools: Vec<CachedToolDetail>,
    pub(crate) streaming_tool: Option<(u64, u64)>,
    pub(crate) live_bash_revision: u64,
    pub(crate) thinking_run: Option<usize>,
    pub(crate) summary_card: Option<EntryId>,
}

impl TranscriptAtom {
    pub(crate) fn new(text_start: usize, text_end: usize, kind: TranscriptBlockKind) -> Self {
        Self {
            mappings: Vec::new(),
            links: Vec::new(),
            text_start,
            text_end,
            kind,
            rows: Vec::new(),
            tools: Vec::new(),
            streaming_tool: None,
            live_bash_revision: 0,
            thinking_run: None,
            summary_card: None,
        }
    }

    /// Appends `rows`, continuing the atom's open last row when it has no newline.
    pub(crate) fn append(&mut self, rows: &[Line<'static>]) {
        widgets::text::append_rows(&mut self.rows, rows);
    }

    /// Whether the atom's text ends with a newline.
    pub(crate) fn ends_with_newline(&self) -> bool {
        self.rows.last().is_some_and(widgets::text::is_blank_row)
    }
}

#[derive(Clone, Default)]
pub(crate) struct TranscriptParseState {
    pub(crate) markdown: MarkdownLayout,
    /// First source segment whose reference definitions changed during this
    /// parse. A tail replay may have retained rows depending on this segment.
    pub(crate) references_changed_at: Option<usize>,
    pub(crate) in_markdown: bool,
    pub(crate) carried_style: CarriedStyle,
    pub(crate) thinking: ThinkingParsePoint,
    /// The summary card the parser is inside, when the markers opened one.
    pub(crate) summary_card: Option<EntryId>,
    /// Whether the rendered output emitted so far ends with a newline. Closing an open code fence
    /// depends on the accumulated output, not on the fragment being built.
    pub(crate) accumulated_ends_with_newline: bool,
    /// Whether the output emitted so far is inside a theme-style span whose background is the user
    /// message band.
    pub(crate) in_user_message_band: bool,
}

pub(crate) struct TranscriptLayout {
    pub(crate) key: RenderKey,
    /// Blocks covering `0..consumed`, plus the open tail block that starts at `consumed`.
    pub(crate) blocks: Vec<CachedBlock>,
    /// Bumped whenever the cached rows or their text change, so a caller can tell a repaint of the
    /// same document from a frame that has to read it again.
    pub(crate) revision: u64,
    pub(crate) consumed: usize,
    pub(crate) markdown: MarkdownLayout,
    pub(crate) in_markdown: bool,
    pub(crate) in_user_message_band: bool,
    pub(crate) carried_style: CarriedStyle,
    pub(crate) thinking: ThinkingParsePoint,
    pub(crate) summary_card: Option<EntryId>,
    pub(crate) text_len: usize,
    pub(crate) text_revision: u64,
    /// `line_starts[i]` is the first line index of block `i`; the last entry is the total.
    pub(crate) line_starts: Vec<usize>,
    pub(crate) tool_detail_lines: Vec<(u64, usize)>,
    /// The first transcript line of every user message band, in document order.
    pub(crate) user_prompt_lines: Vec<usize>,
    /// Every transcript line a thinking run occupies, so a click anywhere on the run toggles it.
    pub(crate) thinking_hit_lines: Vec<(usize, usize)>,
    /// Every transcript line a summary card occupies, so a click anywhere on the card toggles it.
    pub(crate) summary_card_hit_lines: Vec<(EntryId, usize)>,
    pub(crate) focused_line: Option<usize>,
    /// The visible text of the laid-out rows, extracted when a frame first asks for it.
    pub(crate) plain: RefCell<PlainRows>,
}

/// The visible text of the laid-out rows, one entry per row.
///
/// A search or selection keeps the document text alive between frames. The layout only borrows
/// that ownership so it can share an unchanged snapshot or extract just the rows that changed.
#[derive(Default)]
pub(crate) struct PlainRows {
    rows: Weak<PlainRowSnapshot>,
    /// How many leading entries of `rows` still hold the text of the rows laid out now.
    pub(crate) valid: usize,
}

const PLAIN_ROW_CHUNK: usize = 128;

/// An immutable view of the plain rows. A new tail shares the old stable chunks.
#[derive(Clone, Default)]
pub(crate) struct PlainRowSnapshot {
    chunks: Vec<Arc<Vec<CopyRow>>>,
    len: usize,
}

#[derive(Clone, PartialEq, Eq)]
struct CopyRow {
    text: String,
    join: Option<String>,
}

impl PlainRowSnapshot {
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn line(&self, index: usize) -> Option<&str> {
        self.chunks
            .get(index / PLAIN_ROW_CHUNK)?
            .get(index % PLAIN_ROW_CHUNK)
            .map(|row| row.text.as_str())
    }

    pub(crate) fn join(&self, index: usize) -> Option<&str> {
        self.chunks
            .get(index / PLAIN_ROW_CHUNK)?
            .get(index % PLAIN_ROW_CHUNK)?
            .join
            .as_deref()
    }

    pub(crate) fn lines(&self) -> impl Iterator<Item = &str> {
        self.chunks
            .iter()
            .flat_map(|chunk| chunk.iter().map(|row| row.text.as_str()))
    }

    pub(crate) fn common_prefix(&self, other: &Self) -> usize {
        let mut rows = 0;
        for (left, right) in self.chunks.iter().zip(&other.chunks) {
            if Arc::ptr_eq(left, right) {
                rows += left.len();
            } else {
                let equal = left
                    .iter()
                    .zip(right.iter())
                    .take_while(|(left, right)| left == right)
                    .count();
                rows += equal;
                if equal != PLAIN_ROW_CHUNK {
                    break;
                }
            }
        }
        rows
    }

    fn replace_tail(&mut self, valid: usize, rows: impl IntoIterator<Item = CopyRow>) {
        let chunks = valid / PLAIN_ROW_CHUNK;
        let tail = valid % PLAIN_ROW_CHUNK;
        self.chunks.truncate(chunks + usize::from(tail != 0));
        if tail != 0 {
            Arc::make_mut(&mut self.chunks[chunks]).truncate(tail);
        }
        self.len = valid;
        for row in rows {
            if self.len.is_multiple_of(PLAIN_ROW_CHUNK) {
                self.chunks
                    .push(Arc::new(Vec::with_capacity(PLAIN_ROW_CHUNK)));
            }
            let index = self.len / PLAIN_ROW_CHUNK;
            Arc::make_mut(&mut self.chunks[index]).push(row);
            self.len += 1;
        }
    }
}

impl TranscriptLayout {
    /// Points the re-parse of the open tail at the last block.
    pub(crate) fn adopt_tail_state(&mut self) {
        match self.blocks.last() {
            Some(block) => {
                self.consumed = block.text_start;
                self.markdown = block.markdown_before.clone();
                self.in_markdown = block.in_markdown_before;
                self.in_user_message_band = block.in_user_message_band_before;
                self.carried_style = block.carried_style_before;
                self.thinking = block.thinking_before;
                self.summary_card = block.summary_card_before;
            }
            None => {
                self.consumed = self.text_len;
                self.markdown = MarkdownLayout::default();
                self.in_markdown = false;
                self.in_user_message_band = false;
                self.carried_style = CarriedStyle::default();
                self.thinking = ThinkingParsePoint::default();
                self.summary_card = None;
            }
        }
    }

    /// Points the re-parse of the open tail at the first block whose text reaches past `len`, so
    /// the tail refresh drops that block and every block after it and parses their text again.
    pub(crate) fn reopen_at(&mut self, len: usize) {
        let Some(first) = self.blocks.iter().position(|block| block.text_end > len) else {
            return;
        };
        self.blocks.truncate(first + 1);
        self.adopt_tail_state();
    }

    pub(crate) fn refresh_summaries(&mut self) {
        self.refresh_summaries_from(0);
    }

    /// Recomputes the line prefix sums and the tool, user-prompt, thinking, and summary-card line
    /// indexes from `from` onwards.
    pub(crate) fn refresh_summaries_from(&mut self, from: usize) {
        let from = from.min(self.blocks.len());
        let mut line_starts = std::mem::take(&mut self.line_starts);
        let mut tool_detail_lines = std::mem::take(&mut self.tool_detail_lines);
        let mut user_prompt_lines = std::mem::take(&mut self.user_prompt_lines);
        let mut thinking_hit_lines = std::mem::take(&mut self.thinking_hit_lines);
        let mut summary_card_hit_lines = std::mem::take(&mut self.summary_card_hit_lines);
        line_starts.truncate(from + 1);
        if line_starts.is_empty() {
            line_starts.push(0);
        }
        let mut line = *line_starts.last().expect("line starts has the first entry");
        let plain = self.plain.get_mut();
        plain.valid = plain.valid.min(line);
        tool_detail_lines.retain(|(_, tool_line)| *tool_line < line);
        user_prompt_lines.retain(|prompt_line| *prompt_line < line);
        thinking_hit_lines.retain(|(_, hit_line)| *hit_line < line);
        summary_card_hit_lines.retain(|(_, hit_line)| *hit_line < line);
        if self.focused_line.is_some_and(|focused| focused >= line) {
            self.focused_line = None;
        }
        self.revision = self.revision.wrapping_add(1);
        // The band can open in the block before `from`; only its first row is a prompt start.
        let mut in_user_band = from
            .checked_sub(1)
            .and_then(|previous| self.blocks.get(previous))
            .is_some_and(|block| block.line_band.last().copied().unwrap_or(false));
        for index in from..self.blocks.len() {
            for tool in &self.blocks[index].tools {
                tool_detail_lines.push((tool.id, line));
                if self.key.focused == Some(tool.id) {
                    self.focused_line = Some(line);
                }
            }
            let band_rows = self.blocks[index].lines.len();
            for row in 0..band_rows {
                // The flags of the wrapped lines: a wrapped row of a message stays in its band.
                let band = self.blocks[index]
                    .line_band
                    .get(row)
                    .copied()
                    .unwrap_or(false);
                if band && !in_user_band {
                    user_prompt_lines.push(line.saturating_add(row));
                }
                in_user_band = band;
            }
            if let Some(run) = self.blocks[index].thinking_run {
                let rows = self.blocks[index].lines.len();
                thinking_hit_lines.extend((line..line.saturating_add(rows)).map(|row| (run, row)));
            }
            if let Some(card) = self.blocks[index].summary_card {
                let rows = self.blocks[index].lines.len();
                summary_card_hit_lines
                    .extend((line..line.saturating_add(rows)).map(|row| (card, row)));
            }
            line = line.saturating_add(self.blocks[index].lines.len());
            line_starts.push(line);
        }
        self.line_starts = line_starts;
        self.tool_detail_lines = tool_detail_lines;
        self.user_prompt_lines = user_prompt_lines;
        self.thinking_hit_lines = thinking_hit_lines;
        self.summary_card_hit_lines = summary_card_hit_lines;
    }
}

/// Inputs that change what the transcript renders; any difference rebuilds the block cache.
pub(crate) struct TranscriptRenderRequest<'a> {
    pub(crate) expanded: &'a HashSet<u64>,
    pub(crate) all_tool_details_expanded: bool,
    pub(crate) focused: Option<u64>,
    pub(crate) width: usize,
    pub(crate) workspace_root: Option<&'a Path>,
    pub(crate) hide_thinking: bool,
    pub(crate) toggled_thinking: &'a HashSet<usize>,
    pub(crate) summary_cards_expanded: bool,
    pub(crate) toggled_summary_cards: &'a HashSet<EntryId>,
    pub(crate) tool_details_key: &'a str,
}

/// Borrowed view over the cached, already wrapped transcript lines.
pub(crate) struct RenderedTranscript<'a> {
    pub(crate) source_revision: SourceRevision,
    pub(crate) blocks: &'a [CachedBlock],
    pub(crate) line_starts: &'a [usize],
    /// The visible text of every cached row, indexed by transcript line.
    pub(crate) plain: &'a RefCell<PlainRows>,
    pub(crate) tool_detail_lines: &'a [(u64, usize)],
    pub(crate) user_prompt_lines: &'a [usize],
    pub(crate) thinking_hit_lines: &'a [(usize, usize)],
    pub(crate) summary_card_hit_lines: &'a [(EntryId, usize)],
    pub(crate) focused_line: Option<usize>,
}

impl RenderedTranscript<'_> {
    pub(crate) fn row_join(&self, index: usize) -> Option<&str> {
        let block = self
            .line_starts
            .partition_point(|&start| start <= index)
            .checked_sub(1)?;
        let (view, map) = self
            .blocks
            .get(block)?
            .row_mapping(index - self.line_starts[block])?;
        view.join(map)
    }

    pub(crate) fn line_count(&self) -> usize {
        self.line_starts.last().copied().unwrap_or(0).max(1)
    }

    /// The tool cards that cover any of the lines `start..end`, in transcript order.
    pub(crate) fn tool_card_spans(&self, start: usize, end: usize) -> Vec<ToolCardSpan> {
        let first_block = match self.line_starts.binary_search(&start) {
            Ok(index) => index,
            Err(index) => index.saturating_sub(1),
        };
        let mut spans = Vec::new();
        for (index, block) in self.blocks.iter().enumerate().skip(first_block) {
            let Some(&block_start) = self.line_starts.get(index) else {
                break;
            };
            if block_start >= end {
                break;
            }
            // A tool can share a layout block with adjacent transcript content.
            for tool in &block.tools {
                let first_line = block_start + tool.line_offset;
                let rows = tool
                    .rows
                    .saturating_sub(1)
                    .min(block.lines.len().saturating_sub(tool.line_offset));
                if rows > 0 && first_line < end && first_line + rows > start {
                    spans.push(ToolCardSpan {
                        id: tool.id,
                        first_line,
                        rows,
                        scrollable: tool.scrollable,
                        viewport: tool.viewport,
                    });
                }
            }
        }
        spans
    }

    pub(crate) fn line(&self, index: usize) -> &Line<'static> {
        if self.line_starts.last().copied().unwrap_or(0) == 0 {
            return &widgets::text::EMPTY_LINE;
        }
        let index = index.min(self.line_count() - 1);
        let block_index = match self.line_starts.binary_search(&index) {
            Ok(block_index) => block_index.min(self.blocks.len() - 1),
            Err(insert_at) => insert_at.saturating_sub(1),
        };
        let block = &self.blocks[block_index];
        block
            .line(index.saturating_sub(self.line_starts[block_index]))
            .unwrap_or(&widgets::text::EMPTY_LINE)
    }

    /// Whether the cached line at `index` belongs to a user message band.
    pub(crate) fn line_is_band(&self, index: usize) -> bool {
        if self.line_starts.last().copied().unwrap_or(0) == 0 {
            return false;
        }
        let index = index.min(self.line_count() - 1);
        let block_index = match self.line_starts.binary_search(&index) {
            Ok(block_index) => block_index.min(self.blocks.len() - 1),
            Err(insert_at) => insert_at.saturating_sub(1),
        };
        self.blocks[block_index]
            .line_band
            .get(index.saturating_sub(self.line_starts[block_index]))
            .copied()
            .unwrap_or(false)
    }

    /// Cached non-OSC8 link regions on visual transcript line `index`.
    pub(crate) fn row_links(&self, index: usize) -> &[vanora_tui_sdk::markdown::Link] {
        if self.line_starts.last().copied().unwrap_or(0) == 0 || index >= self.line_count() {
            return &[];
        }
        let block_index = match self.line_starts.binary_search(&index) {
            Ok(block_index) => block_index.min(self.blocks.len() - 1),
            Err(insert_at) => insert_at.saturating_sub(1),
        };
        let links = &self.blocks[block_index].links;
        if links.is_empty() {
            return &[];
        }
        let local_row = index.saturating_sub(self.line_starts[block_index]);
        let start = links.partition_point(|link| link.row < local_row);
        let end = start + links[start..].partition_point(|link| link.row == local_row);
        &links[start..end]
    }

    /// Transcript line where each visible tool block starts, in transcript order.
    pub(crate) fn tool_detail_lines(&self) -> &[(u64, usize)] {
        self.tool_detail_lines
    }

    /// The first transcript line of every user message band, in document order.
    pub(crate) fn user_prompt_lines(&self) -> &[usize] {
        self.user_prompt_lines
    }

    /// The first transcript line of the block that holds byte `offset` of the transcript text,
    /// or of the block after it when the offset falls between blocks.
    pub(crate) fn line_at_text(&self, offset: usize) -> usize {
        let block = self
            .blocks
            .partition_point(|block| block.text_end <= offset);
        self.line_starts
            .get(block)
            .or(self.line_starts.last())
            .copied()
            .unwrap_or(0)
    }

    /// Transcript lines each thinking run occupies, in transcript order.
    pub(crate) fn thinking_hit_lines(&self) -> &[(usize, usize)] {
        self.thinking_hit_lines
    }

    /// Transcript lines each summary card occupies, in transcript order.
    pub(crate) fn summary_card_hit_lines(&self) -> &[(EntryId, usize)] {
        self.summary_card_hit_lines
    }

    pub(crate) fn focused_line(&self) -> Option<usize> {
        self.focused_line
    }

    /// The visible text of every row, `line_count` entries, extracting only the rows that changed
    /// since a frame last asked for it.
    pub(crate) fn plain_rows(&self) -> Arc<PlainRowSnapshot> {
        let mut plain = self.plain.borrow_mut();
        let mut rows = plain.rows.upgrade().unwrap_or_default();
        let count = self.line_count();
        if plain.valid < count || rows.len() != count {
            let valid = plain.valid.min(count).min(rows.len());
            Arc::make_mut(&mut rows).replace_tail(
                valid,
                (valid..count).map(|index| CopyRow {
                    text: widgets::text::copy_row_text(self.line(index)),
                    join: self.row_join(index).map(str::to_owned),
                }),
            );
            plain.valid = count;
        }
        plain.rows = Arc::downgrade(&rows);
        rows
    }
}
