//! Markdown rendering to ratatui rows.
//!
//! Every run is styled with a theme token and emitted as a [`Span`], so the transcript no longer
//! recovers its markdown styling from an ANSI string. Wrapping mirrors the ANSI wrapper the frozen
//! oracle still uses: the same word and CJK breaking, the same trailing-space trimming, and the
//! same one-row-per-source-line shape.

use std::{borrow::Cow, collections::BTreeMap};

use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    display_width, grapheme_width, is_cjk_break_grapheme, parse_osc8_sequence,
    terminal_escape_sequence_len, terminal_hyperlink_target, terminal_supports_hyperlinks, theme,
    widgets::{
        ansi::{SgrState, sgr_params},
        mermaid, text,
    },
};

/// One rendered row: styled runs in paint order.
type Row = Vec<Span<'static>>;

#[derive(Clone, PartialEq)]
pub(crate) struct MarkdownReference {
    destination: String,
}

/// The fence, list, and reference state a transcript carries across markdown segments.
///
/// Two equal layouts render the text after them identically, which is what lets the transcript
/// stop re-parsing once a re-parse reaches a block that starts from the same layout.
#[derive(Clone, Default, PartialEq)]
pub(crate) struct MarkdownLayout {
    fence: Option<MarkdownFenceLayout>,
    width: usize,
    references: BTreeMap<String, MarkdownReference>,
    lists: Vec<MarkdownListLevel>,
    in_html_comment: bool,
}

#[derive(Clone, PartialEq)]
struct MarkdownFenceLayout {
    character: char,
    minimum_length: usize,
    language: String,
    in_block_comment: bool,
}

#[derive(Clone, PartialEq)]
struct MarkdownListLevel {
    indent: usize,
    depth: usize,
    ordered: bool,
    next_number: u64,
    marker_width: usize,
}

struct MarkdownListMarker<'a> {
    indent: usize,
    ordered: bool,
    number: u64,
    marker: &'a str,
    task: Option<bool>,
    content: &'a str,
}

pub(crate) struct MarkdownInlineContext<'a> {
    pub(crate) references: &'a BTreeMap<String, MarkdownReference>,
    pub(crate) hyperlinks: bool,
}

/// The rows one markdown segment renders to.
#[allow(dead_code)] // Frozen-oracle path; removed in the cleanup review.
pub(crate) struct MarkdownRows {
    pub(crate) lines: Vec<Line<'static>>,
    /// Whether the rendered markdown ends with a newline, which the block assembly splits on.
    pub(crate) ends_with_newline: bool,
    /// How many input lines the rows cover when the render stopped at a cut; `None` when it
    /// rendered the rest of the input.
    pub(crate) used_lines: Option<usize>,
}

/// Expands the tabs of a markdown segment the way the renderer measures them, copying the text
/// only when it has a tab.
pub(crate) fn normalize(text: &str) -> Cow<'_, str> {
    if text.contains('\t') {
        Cow::Owned(text.replace('\t', "   "))
    } else {
        Cow::Borrowed(text)
    }
}

/// One markdown segment, prepared once to be rendered a block at a time.
///
/// The text is split into lines and scanned for reference definitions when it is prepared, so
/// rendering one block costs that block: copying and scanning the rest of the segment for every
/// block made a segment rendered in many blocks quadratic in its length.
pub(crate) struct MarkdownSource<'a> {
    /// The segment after [`normalize`].
    text: &'a str,
    thinking: bool,
    lines: Vec<&'a str>,
    /// Where each line starts in `text`.
    line_starts: Vec<usize>,
    /// Whether each line is a reference definition, which renders no row of its own.
    definitions: Vec<bool>,
    /// The `markdown.codeBlockIndent` preference, read once for the segment.
    code_block_indent: String,
    /// Whether the `markdown.mermaid` preference renders mermaid fences as diagrams.
    mermaid_enabled: bool,
}

impl<'a> MarkdownSource<'a> {
    /// Prepares `text`, which [`normalize`] returned, and adds the reference definitions it holds
    /// to `layout`.
    pub(crate) fn new(text: &'a str, layout: &mut MarkdownLayout, thinking: bool) -> Self {
        let mut lines = Vec::new();
        let mut line_starts = Vec::new();
        let mut start = 0;
        for line in text.split('\n') {
            lines.push(line);
            line_starts.push(start);
            start += line.len() + 1;
        }
        let definitions = links::collect_markdown_references(&lines, layout);
        Self {
            text,
            thinking,
            lines,
            line_starts,
            definitions,
            code_block_indent: crate::preferences::markdown_code_block_indent(),
            mermaid_enabled: crate::preferences::markdown_mermaid()
                != crate::preferences::MarkdownMermaidMode::Off,
        }
    }

    /// The text from the start of line `index` to the end of the segment.
    fn tail(&self, index: usize) -> &'a str {
        &self.text[self.line_starts[index]..]
    }
}

/// The rows of one markdown segment, wrapped to `width`.
///
/// The transcript renders through [`MarkdownSource`], which it prepares once per segment; a short
/// text rendered whole (a `/btw` answer, the tests, the benchmark) renders at once with this.
#[allow(dead_code)] // Still the frozen-oracle path; the transcript migrates after these pages.
pub(crate) fn markdown_lines(
    text: &str,
    layout: &mut MarkdownLayout,
    width: usize,
) -> MarkdownRows {
    let normalized = normalize(text);
    let source = MarkdownSource::new(&normalized, layout, false);
    markdown_source_rows(&source, 0, layout, width, false)
}

/// The rows of `source` from line `first_line` on, wrapped to `width`.
///
/// With `stop_at_cut` the render ends at the first cut: the end of a blank line outside a fence,
/// or the end of a line inside a fence that can no longer be replaced by a diagram. The rows
/// before a cut do not depend on the text after it, so the next call continues from the same
/// layout at the line after the cut, and a transcript that streams in is parsed one block at a
/// time instead of whole on every frame. `used_lines` counts the lines from `first_line`.
pub(crate) fn markdown_source_rows(
    source: &MarkdownSource<'_>,
    first_line: usize,
    layout: &mut MarkdownLayout,
    width: usize,
    stop_at_cut: bool,
) -> MarkdownRows {
    let mut rows = Rows::default();
    let used_lines =
        render::append_layout(&mut rows, source, first_line, layout, width, stop_at_cut);
    MarkdownRows {
        lines: rows.lines,
        ends_with_newline: rows.terminated,
        used_lines,
    }
}

/// Appends the closer of a fence a segment ended inside of.
///
/// `accumulated_ends_with_newline` is whether the rows rendered before this segment end with a
/// newline: the closer always starts its own row, but ending the open row first leaves a blank row
/// in front of it.
#[allow(dead_code)] // Frozen-oracle path; removed in the cleanup review.
pub(crate) fn close_layout(
    lines: &mut Vec<Line<'static>>,
    layout: &MarkdownLayout,
    accumulated_ends_with_newline: bool,
) {
    if layout.fence.is_none() {
        return;
    }
    if !accumulated_ends_with_newline {
        lines.push(text::line(Vec::new()));
    }
    let mut row = Styled::default();
    row.decoration("mdCodeBlockBorder", CODE_BLOCK_CLOSE, true);
    lines.push(text::line(row.spans));
}

/// The rail every code row of a fenced block starts with.
pub(crate) const CODE_BLOCK_RAIL: &str = "│";
/// The corner that closes a fenced code block.
pub(crate) const CODE_BLOCK_CLOSE: &str = "╰─";

/// The corner that opens a fenced code block, naming its language when the fence gives one.
pub(crate) fn code_block_opening(language: &str) -> String {
    let language = language.trim();
    if language.is_empty() {
        "╭─".to_owned()
    } else {
        format!("╭─ {language}")
    }
}

/// The gap between the rail and the code: the configured indent, less the rail's own column.
pub(crate) fn code_rail_indent(indent: &str) -> &str {
    let mut characters = indent.char_indices();
    match characters.next() {
        Some((_, ' ')) => &indent[1..],
        Some(_) => indent,
        None => " ",
    }
}

/// Rows accumulated for one segment, and whether the last one is already terminated.
///
/// Markdown blocks are separated by newlines, so the renderer only has to know whether the next
/// row starts a new line or extends the one the segment ends with.
#[derive(Default)]
struct Rows {
    lines: Vec<Line<'static>>,
    terminated: bool,
}

impl Rows {
    fn push(&mut self, row: Row, has_newline: bool) {
        match self.lines.last_mut() {
            Some(last) if !self.terminated => last.spans.extend(row),
            _ => self.lines.push(text::line(row)),
        }
        self.terminated = has_newline;
    }

    fn push_rows(&mut self, rows: Vec<Row>, final_newline: bool) {
        let count = rows.len();
        for (index, row) in rows.into_iter().enumerate() {
            self.push(row, index + 1 < count || final_newline);
        }
    }

    fn newline(&mut self) {
        if self.terminated || self.lines.is_empty() {
            self.lines.push(text::line(Vec::new()));
        }
        self.terminated = true;
    }

    fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    fn ends_with_blank_line(&self) -> bool {
        self.terminated
            && self.lines.len() >= 2
            && self.lines.last().is_some_and(|row| row.spans.is_empty())
    }
}

/// Pushes inline output, splitting the rows a multi-line formula inside it renders to.
fn push_inline_rows(rows: &mut Rows, spans: Vec<Span<'static>>, has_newline: bool) {
    let mut parts: Vec<Row> = vec![Vec::new()];
    for span in spans {
        let mut rest = span.content.as_ref();
        while let Some(newline) = rest.find('\n') {
            if newline > 0 {
                parts
                    .last_mut()
                    .expect("a row is open")
                    .push(text::span(span.style, rest[..newline].to_owned()));
            }
            parts.push(Vec::new());
            rest = &rest[newline + 1..];
        }
        if !rest.is_empty() {
            parts
                .last_mut()
                .expect("a row is open")
                .push(text::span(span.style, rest.to_owned()));
        }
    }
    let count = parts.len();
    for (index, part) in parts.into_iter().enumerate() {
        rows.push(part, index + 1 < count || has_newline);
    }
}

/// Ends the paragraph before a block, keeping Pi's single blank line between them.
fn block_spacing(rows: &mut Rows, last_was_paragraph: &mut bool) {
    if *last_was_paragraph && !rows.is_empty() && !rows.ends_with_blank_line() {
        rows.newline();
    }
    *last_was_paragraph = false;
}

impl<'a> MarkdownInlineContext<'a> {
    fn layout(layout: &'a MarkdownLayout) -> Self {
        Self {
            references: &layout.references,
            hyperlinks: terminal_supports_hyperlinks(),
        }
    }
}

/// Styled runs of one row, plus the style a run without SGR of its own inherits.
///
/// A run that carries a color or a modifier emits its own sequence and resets after it, so the
/// style in force falls back to the default; only a run without one inherits. The frozen ANSI
/// renderer painted the same cells, which is what the equivalence tests compare.
#[derive(Clone, Default)]
struct Styled {
    spans: Vec<Span<'static>>,
    carried: Style,
}

impl Styled {
    /// A run styled by the inline flags.
    fn push(&mut self, style: u16, text: &str) {
        self.run(inline_style(style), text);
    }

    /// A run painted with one theme foreground token.
    fn foreground(&mut self, token: &str, text: &str) {
        self.run(theme::fg(token), text);
    }

    /// A frame glyph painted in `token`: a code block's rail or corner. It is left out of a copy
    /// and of the selection highlight; `border_row` marks a row the glyph is the only text of.
    fn decoration(&mut self, token: &str, text: &str, border_row: bool) {
        if text.is_empty() {
            return;
        }
        let style = theme::fg(token);
        let style = if border_row {
            text::frame_decoration(style)
        } else {
            text::decoration(style)
        };
        self.spans.push(text::span(style, text.to_owned()));
    }

    /// Text that carries no styling of its own.
    fn plain(&mut self, text: &str) {
        self.run(Style::default(), text);
    }

    /// Continues the row in `style`, which is what a run cut by a wrap left in force.
    fn resume(&mut self, style: Style) {
        self.carried = style;
    }

    /// A row that starts in the style the row before it left in force.
    fn follow(previous: Style) -> Self {
        Self {
            spans: Vec::new(),
            carried: previous,
        }
    }

    /// An escape sequence, which paints no cell.
    fn push_sequence(&mut self, sequence: &str) {
        self.spans
            .push(text::span(Style::default(), sequence.to_owned()));
    }

    /// Appends another row's runs, re-resolved against the style in force here.
    fn extend(&mut self, other: Styled) {
        self.extend_spans(other.spans);
    }

    fn extend_spans(&mut self, spans: impl IntoIterator<Item = Span<'static>>) {
        for span in spans {
            self.run(span.style, &span.content);
        }
    }

    fn run(&mut self, style: Style, text: &str) {
        if text.is_empty() {
            return;
        }
        let mut effective = self.carried;
        if let Some(fg) = style.fg
            && fg != Color::Reset
        {
            effective.fg = Some(fg);
        }
        if let Some(bg) = style.bg
            && bg != Color::Reset
        {
            effective.bg = Some(bg);
        }
        effective = effective.add_modifier(style.add_modifier);
        self.spans.push(text::span(effective, text.to_owned()));
        if emits_sequence(style) {
            self.carried = Style::default();
        }
    }

    fn add_modifier(&mut self, modifier: Modifier) {
        self.carried = self.carried.add_modifier(modifier);
    }

    fn remove_modifier(&mut self, modifier: Modifier) {
        self.carried = self.carried.remove_modifier(modifier);
    }

    /// Drops trailing whitespace, keeping the escape sequences that follow it.
    fn trim_end(&mut self) {
        let mut tail: Vec<String> = Vec::new();
        while let Some(last) = self.spans.last_mut() {
            let content = last.content.to_string();
            let (text, sequences) = split_trailing_sequences(&content);
            tail.insert(0, sequences.to_owned());
            let trimmed = text.trim_end_matches(char::is_whitespace);
            if trimmed.is_empty() {
                self.spans.pop();
                continue;
            }
            if trimmed.len() < text.len() {
                last.content = std::borrow::Cow::Owned(trimmed.to_owned());
            }
            break;
        }
        for sequence in tail {
            if !sequence.is_empty() {
                self.push_sequence(&sequence);
            }
        }
    }
}

/// Whether a run painted with `style` emits its own SGR sequence, which also resets after it.
fn emits_sequence(style: Style) -> bool {
    style.fg.is_some_and(|color| color != Color::Reset)
        || style.bg.is_some_and(|color| color != Color::Reset)
        || !style.add_modifier.is_empty()
}

const INLINE_BOLD: u16 = 1 << 0;
const INLINE_ITALIC: u16 = 1 << 1;
const INLINE_STRIKETHROUGH: u16 = 1 << 2;
const INLINE_CODE: u16 = 1 << 3;
const INLINE_LINK: u16 = 1 << 4;
const INLINE_HEADING: u16 = 1 << 5;
const INLINE_QUOTE: u16 = 1 << 6;
const INLINE_LINK_URL: u16 = 1 << 7;
const INLINE_TEXT: u16 = 1 << 8;
const INLINE_UNDERLINE: u16 = 1 << 9;

/// The cell style of an inline run, matching the SGR parameters the ANSI renderer emitted.
fn inline_style(style: u16) -> Style {
    let color_token = if style & INLINE_CODE != 0 {
        Some("mdCode")
    } else if style & INLINE_LINK_URL != 0 {
        Some("mdLinkUrl")
    } else if style & INLINE_LINK != 0 {
        Some("mdLink")
    } else if style & INLINE_HEADING != 0 {
        Some("mdHeading")
    } else if style & INLINE_QUOTE != 0 {
        Some("mdQuote")
    } else if style & INLINE_TEXT != 0 {
        Some("text")
    } else {
        None
    };
    let mut cell = color_token.map_or_else(Style::default, theme::fg);
    if style & INLINE_BOLD != 0 {
        cell = cell.add_modifier(Modifier::BOLD);
    }
    if style & INLINE_ITALIC != 0 {
        cell = cell.add_modifier(Modifier::ITALIC);
    }
    if style & INLINE_UNDERLINE != 0 {
        cell = cell.add_modifier(Modifier::UNDERLINED);
    }
    if style & INLINE_STRIKETHROUGH != 0 {
        cell = cell.add_modifier(Modifier::CROSSED_OUT);
    }
    if style & INLINE_LINK != 0 && style & INLINE_UNDERLINE == 0 {
        cell = cell.add_modifier(Modifier::UNDERLINED);
    }
    cell
}

/// Splits the trailing escape sequences off a run, the way `trim_line_end_keeping_ansi` does.
fn split_trailing_sequences(text: &str) -> (&str, &str) {
    let mut end = text.len();
    while let Some(position) = text[..end].rfind('\x1b') {
        let Some(length) = terminal_escape_sequence_len(&text[position..]) else {
            break;
        };
        if position + length != end {
            break;
        }
        end = position;
    }
    (&text[..end], &text[end..])
}

mod code;
mod latex;
mod links;
mod lovely_mermaid;
mod render;
pub(crate) mod sdk;
mod table;

pub(crate) use code::highlight_tool_line;

/// Starts the mermaid engine, which evaluates its bundle off the UI thread, so the first diagram
/// a transcript shows does not wait for it.
pub(crate) fn warm_mermaid_renderer() {
    lovely_mermaid::warm();
}

/// One measured grapheme of a row, with the escape sequences that precede it.
///
/// The wrapper works on graphemes rather than runs because a row break may fall inside a run; the
/// style travels with every grapheme, so no row has to reopen anything.
#[derive(Clone)]
struct Glyph<'a> {
    sequences: String,
    text: &'a str,
    width: usize,
    style: Style,
    /// Whether the glyph's run emits its own SGR sequence, which applies while the run lasts.
    emits: bool,
    /// Whether the glyph ends that run, which resets the style in force.
    closes: bool,
}

impl Glyph<'_> {
    fn width(&self) -> usize {
        self.width
    }

    fn is_whitespace(&self) -> bool {
        !self.text.is_empty() && self.text.chars().all(char::is_whitespace)
    }
}

/// The graphemes of a row, in paint order.
fn glyphs<'a>(spans: &'a [Span<'static>]) -> Vec<Glyph<'a>> {
    let mut result: Vec<Glyph> = Vec::new();
    let mut sequences = String::new();
    for span in spans {
        let emits = emits_sequence(span.style);
        let first = result.len();
        let mut rest = span.content.as_ref();
        while !rest.is_empty() {
            if let Some(length) = terminal_escape_sequence_len(rest) {
                sequences.push_str(&rest[..length]);
                rest = &rest[length..];
                continue;
            }
            let (text, after) = rest.split_at(next_sequence_start(rest));
            rest = after;
            for grapheme in text.graphemes(true) {
                result.push(Glyph {
                    sequences: std::mem::take(&mut sequences),
                    text: grapheme,
                    width: grapheme_width(grapheme),
                    style: span.style,
                    emits,
                    closes: false,
                });
            }
        }
        if emits && result.len() > first {
            result.last_mut().expect("the run has a last glyph").closes = true;
        }
    }
    if !sequences.is_empty() {
        result.push(Glyph {
            sequences,
            text: "",
            width: 0,
            style: Style::default(),
            emits: false,
            closes: false,
        });
    }
    result
}

/// The painted width of a row's graphemes.
fn row_width(glyphs: &[Glyph]) -> usize {
    glyphs.iter().map(Glyph::width).sum()
}

/// The runs of one row, merging neighbouring graphemes that share a style.
///
/// Active OSC 8 hyperlinks wrap each styled text run in its own open/close pair so downstream
/// width measurement (`widgets::text::link_cell`) and painting (`paint_text_line`) treat each span
/// as a self-contained hyperlink cell. Other escape sequences stay in a run of their own.
fn row_spans(glyphs: Vec<Glyph>) -> Row {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut run: Option<(Style, String)> = None;
    let mut open_link: Option<String> = None;
    for glyph in glyphs {
        if !glyph.sequences.is_empty() {
            step_sequences(&glyph.sequences, &mut spans, &mut run, &mut open_link);
        }
        if glyph.text.is_empty() {
            continue;
        }
        match &mut run {
            Some((style, text)) if *style == glyph.style => text.push_str(glyph.text),
            _ => {
                flush_run(&mut spans, &mut run, open_link.as_deref());
                run = Some((glyph.style, glyph.text.to_owned()));
            }
        }
    }
    flush_run(&mut spans, &mut run, open_link.as_deref());
    spans
}

fn step_sequences(
    mut sequences: &str,
    spans: &mut Vec<Span<'static>>,
    run: &mut Option<(Style, String)>,
    open_link: &mut Option<String>,
) {
    let mut passthrough = String::new();
    while let Some(len) = terminal_escape_sequence_len(sequences) {
        let (seq, rest) = sequences.split_at(len);
        sequences = rest;
        if let Some(target) = parse_osc8_sequence(seq) {
            if !passthrough.is_empty() {
                flush_run(spans, run, open_link.as_deref());
                spans.push(text::span(
                    Style::default(),
                    std::mem::take(&mut passthrough),
                ));
            }
            let next_open = target.map(|_| seq.to_owned());
            if *open_link != next_open {
                flush_run(spans, run, open_link.as_deref());
                *open_link = next_open;
            }
        } else {
            passthrough.push_str(seq);
        }
    }
    if !passthrough.is_empty() {
        flush_run(spans, run, open_link.as_deref());
        spans.push(text::span(Style::default(), passthrough));
    }
}

fn flush_run(
    spans: &mut Vec<Span<'static>>,
    run: &mut Option<(Style, String)>,
    open_link: Option<&str>,
) {
    if let Some((style, text)) = run.take() {
        let content = match open_link {
            Some(open) => format!("{open}{text}\x1b]8;;\x1b\\"),
            None => text,
        };
        spans.push(text::span(style, content));
    }
}

/// Splits graphemes at the newlines `wrap_text` breaks on.
fn split_lines(glyphs: Vec<Glyph>) -> Vec<Vec<Glyph>> {
    let mut lines = vec![Vec::new()];
    for glyph in glyphs {
        if glyph.text == "\n" {
            lines.push(Vec::new());
            continue;
        }
        lines.last_mut().expect("a line is always open").push(glyph);
    }
    lines
}

/// Drops a row's trailing whitespace, keeping the escape sequences that follow it.
fn trim_row(mut row: Vec<Glyph>) -> Vec<Glyph> {
    let mut tail: Vec<String> = Vec::new();
    while let Some(last) = row.last() {
        if !last.text.is_empty() && !last.is_whitespace() {
            break;
        }
        let glyph = row.pop().expect("row has a last glyph");
        if !glyph.sequences.is_empty() {
            tail.insert(0, glyph.sequences);
        }
    }
    for sequences in tail {
        row.push(Glyph {
            sequences,
            text: "",
            width: 0,
            style: Style::default(),
            emits: false,
            closes: false,
        });
    }
    row
}

/// The SGR attributes and hyperlink a row break carries onto the next row.
///
/// A run may span several rows, so the sequences seen so far still apply where a row starts; the
/// frozen wrapper reopened them at every break, and the carried state also decides whether a break
/// leaves an empty row behind.
#[derive(Clone, Default)]
struct Carried {
    /// The attributes read from sequences a glyph carries verbatim.
    sgr: SgrState,
    /// The attributes of the run the wrapper is inside of.
    style: Style,
    /// The sequence reopening the hyperlink the wrapper is inside of, if any.
    link: Option<String>,
}

impl Carried {
    fn process(&mut self, sequence: &str) {
        if let Some(link) = parse_osc8_sequence(sequence) {
            self.link = link.is_some().then(|| sequence.to_owned());
            return;
        }
        if let Some(params) = sgr_params(sequence) {
            self.sgr.apply(params);
        }
    }

    /// Moves the state across one glyph: a run sets its style while it lasts and resets at its end.
    fn cross(&mut self, glyph: &Glyph) {
        let mut rest = glyph.sequences.as_str();
        while let Some(length) = terminal_escape_sequence_len(rest) {
            self.process(&rest[..length]);
            rest = &rest[length..];
        }
        if glyph.emits {
            self.style = glyph.style;
        }
        if glyph.closes {
            self.style = Style::default();
        }
    }

    fn is_empty(&self) -> bool {
        self.link.is_none()
            && self.style == Style::default()
            && self.sgr.style() == Style::new().fg(Color::Reset).bg(Color::Reset)
    }

    /// The sequence that closes the hyperlink this state carries.
    fn link_close(&self) -> Option<&'static str> {
        self.link.as_ref()?;
        Some("\x1b]8;;\x1b\\")
    }

    fn style(&self) -> Style {
        if self.style == Style::default() {
            self.sgr.style()
        } else {
            self.style
        }
    }
}

/// The glyph the frozen wrapper synthesized for the carried attributes, when it carried any.
fn carried_glyphs<'a>(carried: &Carried) -> Vec<Glyph<'a>> {
    if carried.is_empty() {
        return Vec::new();
    }
    vec![Glyph {
        sequences: carried.link.clone().unwrap_or_default(),
        text: "",
        width: 0,
        style: carried.style(),
        emits: false,
        closes: false,
    }]
}

/// Ends a row: a hyperlink still open when the row breaks closes and reopens on the next row.
fn close_link(carried: &Carried, row: &mut Vec<Glyph>) {
    if let Some(close) = carried.link_close() {
        row.push(Glyph {
            sequences: close.to_owned(),
            text: "",
            width: 0,
            style: Style::default(),
            emits: false,
            closes: false,
        });
    }
}

fn carried_sequences<'a>(glyphs: &[Glyph<'a>]) -> Vec<Glyph<'a>> {
    glyphs
        .iter()
        .filter(|glyph| glyph.text.is_empty())
        .cloned()
        .collect()
}

/// Breaks one over-long word at the row width.
fn break_long<'a>(
    glyphs: &[Glyph<'a>],
    width: usize,
    carried: &mut Carried,
) -> Vec<(Style, Vec<Glyph<'a>>)> {
    let mut rows: Vec<(Style, Vec<Glyph>)> = Vec::new();
    let mut start = carried.style();
    let mut current = carried_glyphs(carried);
    let mut current_width = 0;
    for glyph in glyphs {
        carried.cross(glyph);
        if glyph.text.is_empty() {
            current.push(glyph.clone());
            continue;
        }
        let glyph_width = glyph.width();
        if current_width + glyph_width > width {
            let mut row = std::mem::take(&mut current);
            close_link(carried, &mut row);
            rows.push((start, row));
            start = carried.style();
            current = carried_glyphs(carried);
            current_width = 0;
        }
        current.push(glyph.clone());
        current_width += glyph_width;
    }
    if !current.is_empty() {
        close_link(carried, &mut current);
        rows.push((start, current));
    }
    if rows.is_empty() {
        rows.push((start, Vec::new()));
    }
    rows
}

fn process_glyphs(carried: &mut Carried, glyphs: &[Glyph]) {
    for glyph in glyphs {
        carried.cross(glyph);
    }
}

/// Wraps one row's graphemes, mirroring `wrap_text`, keeping the style each row inherits.
fn wrap_line(glyphs: Vec<Glyph>, width: usize) -> Vec<(Style, Vec<Glyph>)> {
    if glyphs.is_empty() {
        return vec![(Style::default(), Vec::new())];
    }
    if row_width(&glyphs) <= width {
        return vec![(Style::default(), glyphs)];
    }
    let mut rows: Vec<(Style, Vec<Glyph>)> = Vec::new();
    let mut carried = Carried::default();
    let mut start = Style::default();
    let mut current: Vec<Glyph> = Vec::new();
    let mut current_width = 0;
    // A CJK grapheme stands alone. The only empty glyph before wrapping
    // holds trailing escape sequences, which follow the last token.
    for token in glyphs.chunk_by(|a, b| {
        b.text.is_empty()
            || (!is_cjk_break_grapheme(a.text)
                && !is_cjk_break_grapheme(b.text)
                && a.is_whitespace() == b.is_whitespace())
    }) {
        let whitespace = token[0].is_whitespace() && !is_cjk_break_grapheme(token[0].text);
        let columns = row_width(token);
        if columns > width && !whitespace {
            if !current.is_empty() {
                let mut row = trim_row(std::mem::take(&mut current));
                close_link(&carried, &mut row);
                rows.push((start, row));
            }
            let mut broken = break_long(token, width, &mut carried);
            let (last_start, last) = broken.pop().unwrap_or_default();
            rows.extend(broken);
            start = last_start;
            current_width = row_width(&last);
            current = last;
            continue;
        }
        let total = current_width + columns;
        if total > width && current_width > 0 {
            let mut flushed = trim_row(std::mem::take(&mut current));
            if whitespace {
                // The whitespace itself is dropped at the break; its sequences are not.
                flushed.extend(carried_sequences(token));
                process_glyphs(&mut carried, token);
                close_link(&carried, &mut flushed);
                rows.push((start, flushed));
                start = carried.style();
                current = carried_glyphs(&carried);
                current_width = 0;
                continue;
            }
            close_link(&carried, &mut flushed);
            rows.push((start, flushed));
            start = carried.style();
            current = carried_glyphs(&carried);
            current.extend_from_slice(token);
            current_width = columns;
        } else if whitespace
            && total > width
            && token.iter().any(|glyph| !glyph.sequences.is_empty())
        {
            current.extend(carried_sequences(token));
        } else {
            current.extend_from_slice(token);
            current_width += columns;
        }
        process_glyphs(&mut carried, token);
    }
    if !current.is_empty() {
        let mut row = trim_row(current);
        close_link(&carried, &mut row);
        rows.push((start, row));
    }
    if rows.is_empty() {
        vec![(start, Vec::new())]
    } else {
        rows
    }
}

/// The runs of a row that fits in `width`, merged the way [`row_spans`] merges the wrapper's
/// graphemes, or `None` when the row needs the wrapper: it is wider than `width`, or it holds a
/// newline the wrapper splits at.
///
/// The wrapper leaves a fitting row as it is apart from the runs: neighbouring text of one style
/// becomes one run, empty runs go, and escape sequences stand in runs of their own, the ones that
/// meet with no text between them in one run.
fn fitting_row_spans(spans: &[Span<'static>], width: usize) -> Option<Row> {
    let mut remaining = width;
    let mut row: Row = Vec::new();
    let mut run: Option<(Style, String)> = None;
    let mut open_link: Option<String> = None;
    let mut sequences = String::new();
    for span in spans {
        let mut rest = span.content.as_ref();
        while !rest.is_empty() {
            if let Some(length) = terminal_escape_sequence_len(rest) {
                sequences.push_str(&rest[..length]);
                rest = &rest[length..];
                continue;
            }
            let (text, after) = rest.split_at(next_sequence_start(rest));
            rest = after;
            if text.contains('\n') {
                return None;
            }
            remaining = text::remaining_columns(text, remaining)?;
            if !sequences.is_empty() {
                let pending = std::mem::take(&mut sequences);
                step_sequences(&pending, &mut row, &mut run, &mut open_link);
            }
            match &mut run {
                Some((style, run_text)) if *style == span.style => run_text.push_str(text),
                _ => {
                    flush_run(&mut row, &mut run, open_link.as_deref());
                    run = Some((span.style, text.to_owned()));
                }
            }
        }
    }
    if !sequences.is_empty() {
        step_sequences(&sequences, &mut row, &mut run, &mut open_link);
    }
    flush_run(&mut row, &mut run, open_link.as_deref());
    Some(row)
}

/// Where the first escape sequence after the first character of `text` starts, or its length.
///
/// An escape byte that starts no complete sequence is text, the way the wrapper reads it.
fn next_sequence_start(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut from = 1;
    while let Some(offset) = bytes
        .get(from..)
        .and_then(|tail| tail.iter().position(|byte| *byte == 0x1b))
    {
        let position = from + offset;
        if terminal_escape_sequence_len(&text[position..]).is_some() {
            return position;
        }
        from = position + 1;
    }
    text.len()
}

/// One wrapped row and the style the row before it left in force.
struct WrappedRow {
    /// The style in force where the row starts, which the row's prefix inherits.
    carried: Style,
    spans: Row,
}

/// Wraps runs to `width`, the way `wrap_text` wraps an ANSI row.
fn wrap_styled(spans: Vec<Span<'static>>, width: usize) -> Vec<WrappedRow> {
    let width = width.max(1);
    if spans.is_empty() {
        return vec![WrappedRow {
            carried: Style::default(),
            spans: Vec::new(),
        }];
    }
    // Most rows fit, and the wrapper hands those back with their runs merged; measuring first
    // skips building a glyph buffer for those rows.
    if let Some(spans) = fitting_row_spans(&spans, width) {
        return vec![WrappedRow {
            carried: Style::default(),
            spans,
        }];
    }
    let mut rows = Vec::new();
    for line in split_lines(glyphs(&spans)) {
        rows.extend(
            wrap_line(line, width)
                .into_iter()
                .map(|(carried, glyphs)| WrappedRow {
                    carried,
                    spans: row_spans(glyphs),
                }),
        );
    }
    rows
}

#[cfg(test)]
mod tests;
