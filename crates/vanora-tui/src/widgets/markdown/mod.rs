//! Markdown rendering to ratatui rows.
//!
//! Every run is styled with a theme token and emitted as a [`Span`], so the transcript no longer
//! recovers its markdown styling from an ANSI string. Wrapping mirrors the ANSI wrapper the frozen
//! oracle still uses: the same word and CJK breaking, the same trailing-space trimming, and the
//! same one-row-per-source-line shape.

use std::collections::BTreeMap;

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

#[derive(Clone)]
pub(crate) struct MarkdownReference {
    destination: String,
}

/// The fence, list, and reference state a transcript carries across markdown segments.
#[derive(Clone, Default)]
pub(crate) struct MarkdownLayout {
    fence: Option<MarkdownFenceLayout>,
    width: usize,
    references: BTreeMap<String, MarkdownReference>,
    lists: Vec<MarkdownListLevel>,
    in_html_comment: bool,
}

#[derive(Clone)]
struct MarkdownFenceLayout {
    character: char,
    minimum_length: usize,
    language: String,
    in_block_comment: bool,
}

#[derive(Clone)]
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
pub(crate) struct MarkdownRows {
    pub(crate) lines: Vec<Line<'static>>,
    /// Whether the rendered markdown ends with a newline, which the block assembly splits on.
    pub(crate) ends_with_newline: bool,
    /// How many input lines the rows cover when the render stopped at a blank line; `None` when it
    /// rendered the whole input.
    pub(crate) used_lines: Option<usize>,
}

/// The rows of one markdown segment, wrapped to `width`.
pub(crate) fn markdown_lines(
    text: &str,
    layout: &mut MarkdownLayout,
    width: usize,
) -> MarkdownRows {
    markdown_rows(text, layout, width, false)
}

/// The rows of the markdown up to the end of its first blank line outside a fence.
///
/// A blank line outside a fence ends a markdown block: the rows before it do not depend on the
/// text after it, and the next call continues from the same layout with the rest. A transcript
/// that streams in is parsed one block at a time instead of whole on every frame.
pub(crate) fn markdown_lines_to_cut(
    text: &str,
    layout: &mut MarkdownLayout,
    width: usize,
) -> MarkdownRows {
    markdown_rows(text, layout, width, true)
}

fn markdown_rows(
    text: &str,
    layout: &mut MarkdownLayout,
    width: usize,
    stop_at_blank_line: bool,
) -> MarkdownRows {
    let mut rows = Rows::default();
    let used_lines = render::append_layout(&mut rows, text, layout, width, stop_at_blank_line);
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
    row.foreground("mdCodeBlockBorder", "```");
    lines.push(text::line(row.spans));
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
mod table;

pub(crate) use code::highlight_tool_line;

/// One measured grapheme of a row, with the escape sequences that precede it.
///
/// The wrapper works on graphemes rather than runs because a row break may fall inside a run; the
/// style travels with every grapheme, so no row has to reopen anything.
#[derive(Clone)]
struct Glyph {
    sequences: String,
    text: String,
    style: Style,
    /// Whether the glyph's run emits its own SGR sequence, which applies while the run lasts.
    emits: bool,
    /// Whether the glyph ends that run, which resets the style in force.
    closes: bool,
}

impl Glyph {
    fn width(&self) -> usize {
        if self.text.is_empty() {
            0
        } else {
            grapheme_width(&self.text)
        }
    }

    fn is_whitespace(&self) -> bool {
        !self.text.is_empty() && self.text.chars().all(char::is_whitespace)
    }
}

/// The graphemes of a row, in paint order.
fn glyphs(spans: &[Span<'static>]) -> Vec<Glyph> {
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
            let grapheme = rest
                .graphemes(true)
                .next()
                .expect("a non-empty run has a grapheme");
            rest = &rest[grapheme.len()..];
            result.push(Glyph {
                sequences: std::mem::take(&mut sequences),
                text: grapheme.to_owned(),
                style: span.style,
                emits,
                closes: false,
            });
        }
        if emits && result.len() > first {
            result.last_mut().expect("the run has a last glyph").closes = true;
        }
    }
    if !sequences.is_empty() {
        result.push(Glyph {
            sequences,
            text: String::new(),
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
/// Sequences stay in a run of their own: they paint no cell, and keeping them out of the styled run
/// keeps a hyperlink around the run instead of inside it.
fn row_spans(glyphs: Vec<Glyph>) -> Row {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut run: Option<(Style, String)> = None;
    for glyph in glyphs {
        if !glyph.sequences.is_empty() {
            flush_run(&mut spans, &mut run);
            spans.push(text::span(Style::default(), glyph.sequences));
        }
        if glyph.text.is_empty() {
            continue;
        }
        match &mut run {
            Some((style, text)) if *style == glyph.style => text.push_str(&glyph.text),
            _ => {
                flush_run(&mut spans, &mut run);
                run = Some((glyph.style, glyph.text));
            }
        }
    }
    flush_run(&mut spans, &mut run);
    spans
}

fn flush_run(spans: &mut Vec<Span<'static>>, run: &mut Option<(Style, String)>) {
    if let Some((style, text)) = run.take() {
        spans.push(text::span(style, text));
    }
}

/// One wrapping token: the graphemes a row keeps together.
struct Token {
    glyphs: Vec<Glyph>,
    width: usize,
    whitespace: bool,
}

impl Token {
    fn new(glyphs: Vec<Glyph>, whitespace: bool) -> Self {
        let width = row_width(&glyphs);
        Self {
            glyphs,
            width,
            whitespace,
        }
    }
}

/// Splits graphemes into words, whitespace runs, and single CJK graphemes.
fn split_tokens(glyphs: &[Glyph]) -> Vec<Token> {
    let mut tokens: Vec<Token> = Vec::new();
    let mut current: Vec<Glyph> = Vec::new();
    let mut current_whitespace = None;
    let mut pending: Vec<Glyph> = Vec::new();
    for glyph in glyphs {
        if glyph.text.is_empty() {
            pending.push(glyph.clone());
            continue;
        }
        let whitespace = glyph.is_whitespace();
        if is_cjk_break_grapheme(&glyph.text) {
            if !current.is_empty() {
                tokens.push(Token::new(
                    std::mem::take(&mut current),
                    current_whitespace.unwrap_or(false),
                ));
            }
            let mut token = std::mem::take(&mut pending);
            token.push(glyph.clone());
            tokens.push(Token::new(token, false));
            current_whitespace = None;
            continue;
        }
        if current_whitespace.is_some_and(|kind| kind != whitespace) && !current.is_empty() {
            tokens.push(Token::new(
                std::mem::take(&mut current),
                current_whitespace.unwrap_or(false),
            ));
        }
        if !pending.is_empty() {
            current.append(&mut pending);
        }
        current_whitespace = Some(whitespace);
        current.push(glyph.clone());
    }
    if !pending.is_empty() {
        if current.is_empty() && !tokens.is_empty() {
            let last = tokens.last_mut().expect("token exists");
            last.glyphs.append(&mut pending);
        } else {
            current.append(&mut pending);
        }
    }
    if !current.is_empty() {
        tokens.push(Token::new(current, current_whitespace.unwrap_or(false)));
    }
    tokens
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
            text: String::new(),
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
        for sequence in sequences_of(glyph) {
            self.process(&sequence);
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
fn carried_glyphs(carried: &Carried) -> Vec<Glyph> {
    if carried.is_empty() {
        return Vec::new();
    }
    vec![Glyph {
        sequences: carried.link.clone().unwrap_or_default(),
        text: String::new(),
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
            text: String::new(),
            style: Style::default(),
            emits: false,
            closes: false,
        });
    }
}

fn carried_sequences(glyphs: &[Glyph]) -> Vec<Glyph> {
    glyphs
        .iter()
        .filter(|glyph| glyph.text.is_empty())
        .cloned()
        .collect()
}

/// Breaks one over-long word at the row width.
fn break_long(glyphs: &[Glyph], width: usize, carried: &mut Carried) -> Vec<(Style, Vec<Glyph>)> {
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

/// The escape sequences `glyph` carries, which are the only thing that moves the SGR state.
fn sequences_of(glyph: &Glyph) -> Vec<String> {
    let mut sequences = Vec::new();
    let mut rest = glyph.sequences.as_str();
    while let Some(length) = terminal_escape_sequence_len(rest) {
        sequences.push(rest[..length].to_owned());
        rest = &rest[length..];
    }
    sequences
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
    for token in split_tokens(&glyphs) {
        if token.width > width && !token.whitespace {
            if !current.is_empty() {
                let mut row = trim_row(std::mem::take(&mut current));
                close_link(&carried, &mut row);
                rows.push((start, row));
            }
            let mut broken = break_long(&token.glyphs, width, &mut carried);
            let (last_start, last) = broken.pop().unwrap_or_default();
            rows.extend(broken);
            start = last_start;
            current_width = row_width(&last);
            current = last;
            continue;
        }
        let total = current_width + token.width;
        if total > width && current_width > 0 {
            let mut flushed = trim_row(std::mem::take(&mut current));
            if token.whitespace {
                // The whitespace itself is dropped at the break; its sequences are not.
                flushed.extend(carried_sequences(&token.glyphs));
                process_glyphs(&mut carried, &token.glyphs);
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
            current.extend(token.glyphs.iter().cloned());
            current_width = token.width;
        } else if token.whitespace
            && total > width
            && token.glyphs.iter().any(|glyph| !glyph.sequences.is_empty())
        {
            current.extend(carried_sequences(&token.glyphs));
        } else {
            current.extend(token.glyphs.iter().cloned());
            current_width += token.width;
        }
        process_glyphs(&mut carried, &token.glyphs);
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
