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
        text,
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
}

/// The rows of one markdown segment, wrapped to `width`.
pub(crate) fn markdown_lines(
    text: &str,
    layout: &mut MarkdownLayout,
    width: usize,
) -> MarkdownRows {
    let mut rows = Rows::default();
    append_layout(&mut rows, text, layout, width);
    MarkdownRows {
        lines: rows.lines,
        ends_with_newline: rows.terminated,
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

fn append_layout(rows: &mut Rows, text: &str, layout: &mut MarkdownLayout, width: usize) {
    layout.width = width.max(1);
    let normalized = text.replace('\t', "   ");
    let lines = normalized.split('\n').collect::<Vec<_>>();
    let definitions = collect_markdown_references(&lines, layout);
    let mut index = 0;
    let mut last_was_paragraph = false;
    while index < lines.len() {
        let line = lines[index];
        if index + 1 == lines.len() && line.is_empty() && normalized.ends_with('\n') {
            break;
        }
        let has_newline = index + 1 < lines.len();

        if layout.in_html_comment {
            if let Some(end) = line.find("-->") {
                layout.in_html_comment = false;
                let rest = line[end + 3..].trim();
                if !rest.is_empty() {
                    let rendered =
                        render_inline(rest, INLINE_TEXT, &MarkdownInlineContext::layout(layout));
                    rows.push(rendered.spans, has_newline);
                }
            }
            index += 1;
            continue;
        }

        if layout.fence.is_some() {
            let (character, minimum_length, language) = {
                let fence = layout.fence.as_ref().expect("fence exists");
                (
                    fence.character,
                    fence.minimum_length,
                    fence.language.clone(),
                )
            };
            if is_closing_fence(line, character, minimum_length) {
                layout.fence = None;
                let mut row = Styled::default();
                row.foreground("mdCodeBlockBorder", "```");
                rows.push(row.spans, has_newline);
                if index + 1 < lines.len() && !lines[index + 1].is_empty() {
                    rows.push(Vec::new(), true);
                }
                index += 1;
                continue;
            }
            if index + 1 == lines.len()
                && !normalized.ends_with('\n')
                && is_partial_closing_fence_prefix(line, character, minimum_length)
            {
                index += 1;
                continue;
            }
            let highlighted = {
                let fence = layout.fence.as_mut().expect("fence exists");
                highlight_code_line(line, &language, &mut fence.in_block_comment)
            };
            let mut row = Styled::default();
            row.plain("  ");
            row.extend(highlighted);
            rows.push(row.spans, has_newline);
            index += 1;
            continue;
        }

        if let Some((fence_char, fence_len, language)) = parse_markdown_fence(line) {
            block_spacing(rows, &mut last_was_paragraph);
            let opening = format!("```{language}");
            let mut row = Styled::default();
            row.foreground("mdCodeBlockBorder", &opening);
            rows.push(row.spans, has_newline);
            layout.lists.clear();
            layout.fence = Some(MarkdownFenceLayout {
                character: fence_char,
                minimum_length: fence_len,
                language: language
                    .split(|character: char| character.is_whitespace() || character == ',')
                    .next()
                    .unwrap_or_default()
                    .to_ascii_lowercase(),
                in_block_comment: false,
            });
            index += 1;
            continue;
        }

        let trimmed_line = line.trim_start();
        let latex_opening = if trimmed_line.starts_with("$$") {
            Some(("$$", "$$"))
        } else if trimmed_line.starts_with("\\[") {
            Some(("\\[", "\\]"))
        } else {
            None
        };
        if let Some((opening, closing)) = latex_opening {
            block_spacing(rows, &mut last_was_paragraph);
            let opening_offset = line.find(opening).unwrap_or(0) + opening.len();
            let closed_on_line = line[opening_offset..].contains(closing);
            let mut end_index = index;
            if !closed_on_line {
                end_index = index + 1;
                while end_index < lines.len() {
                    if lines[end_index].contains(closing) {
                        break;
                    }
                    end_index += 1;
                }
                end_index = end_index.min(lines.len() - 1);
            }
            layout.lists.clear();
            for line_index in index..=end_index {
                let line_has_newline = line_index + 1 < lines.len();
                let mut row = Styled::default();
                row.plain(lines[line_index].trim_end());
                rows.push(row.spans, line_has_newline);
            }
            index = end_index + 1;
            continue;
        }

        if is_markdown_html_block_start(line) {
            block_spacing(rows, &mut last_was_paragraph);
            layout.lists.clear();
            let mut end_index = index;
            while end_index + 1 < lines.len() && !lines[end_index + 1].trim().is_empty() {
                end_index += 1;
            }
            for line_index in index..=end_index {
                let content = strip_inline_html_comments(lines[line_index]);
                if content.trim().is_empty() {
                    continue;
                }
                let line_has_newline = line_index + 1 < lines.len();
                let mut row = Styled::default();
                row.plain(content.trim_end());
                rows.push(row.spans, line_has_newline);
            }
            index = end_index + 1;
            continue;
        }

        if definitions[index] {
            if index + 1 < lines.len() && lines[index + 1].is_empty() {
                index += 1;
            }
            index += 1;
            continue;
        }

        if let Some((table, consumed)) = parse_markdown_table(&lines, index) {
            block_spacing(rows, &mut last_was_paragraph);
            layout.lists.clear();
            let context = MarkdownInlineContext::layout(layout);
            let rendered = render_markdown_table(&table, layout.width, &context);
            let last_source_line = index + consumed - 1;
            let last_has_newline = last_source_line + 1 < lines.len();
            let add_blank = lines
                .get(last_source_line + 1)
                .is_some_and(|line| !line.is_empty());
            rows.push_rows(rendered, last_has_newline);
            if add_blank {
                rows.push(Vec::new(), true);
            }
            index += consumed;
            continue;
        }

        if let Some((level, heading)) = markdown_heading(line) {
            block_spacing(rows, &mut last_was_paragraph);
            layout.lists.clear();
            let mut style = INLINE_HEADING | INLINE_TEXT | INLINE_BOLD;
            if level == 1 {
                style |= INLINE_UNDERLINE;
            }
            let styled_text = if level >= 3 {
                format!("{} {heading}", "#".repeat(level))
            } else {
                heading.to_owned()
            };
            let rendered =
                render_inline(&styled_text, style, &MarkdownInlineContext::layout(layout));
            rows.push(rendered.spans, has_newline);
            if index + 1 < lines.len() && !lines[index + 1].is_empty() {
                rows.push(Vec::new(), true);
            }
            index += 1;
            continue;
        }

        if let Some((depth, inner)) = parse_markdown_quote_line(line) {
            block_spacing(rows, &mut last_was_paragraph);
            layout.lists.clear();
            let context = MarkdownInlineContext::layout(layout);
            let content_width = layout.width.saturating_sub(2 * depth).max(1);
            let content_rows = render_quoted_markdown(inner, content_width, &context);
            let rendered = content_rows
                .into_iter()
                .map(|wrapped| {
                    let mut row = Styled::follow(wrapped.carried);
                    for _ in 0..depth {
                        row.foreground("mdQuoteBorder", "│");
                        row.plain(" ");
                    }
                    row.extend_spans(wrapped.spans);
                    row.spans
                })
                .collect::<Vec<_>>();
            rows.push_rows(rendered, has_newline);
            index += 1;
            continue;
        }

        if let Some(marker) = parse_markdown_list_marker(line) {
            block_spacing(rows, &mut last_was_paragraph);
            let rendered = render_markdown_list_item(marker, layout);
            rows.push_rows(rendered, has_newline);
            index += 1;
            continue;
        }

        if !layout.lists.is_empty() && !line.trim().is_empty() && line.starts_with(' ') {
            let level = layout.lists.last().expect("list level exists");
            let prefix = format!(
                "{}{}",
                "    ".repeat(level.depth),
                " ".repeat(level.marker_width)
            );
            let content_width = layout.width.saturating_sub(display_width(&prefix)).max(1);
            let rendered = render_inline(
                line.trim_start(),
                INLINE_TEXT,
                &MarkdownInlineContext::layout(layout),
            );
            let rendered = wrap_styled(rendered.spans, content_width)
                .into_iter()
                .map(|wrapped| {
                    let mut row = Styled::follow(wrapped.carried);
                    row.plain(&prefix);
                    row.extend_spans(wrapped.spans);
                    row.spans
                })
                .collect::<Vec<_>>();
            rows.push_rows(rendered, has_newline);
            index += 1;
            continue;
        }

        layout.lists.clear();

        let trimmed = line.trim_start();
        if let Some(comment_start) = trimmed.find("<!--")
            && trimmed[..comment_start].trim().is_empty()
        {
            if let Some(end) = trimmed[comment_start + 4..].find("-->") {
                let rest = trimmed[comment_start + 4 + end + 3..].trim();
                if rest.is_empty() {
                    if index + 1 < lines.len() && lines[index + 1].is_empty() {
                        index += 1;
                    }
                    index += 1;
                    continue;
                }
            } else {
                layout.in_html_comment = true;
                index += 1;
                continue;
            }
        }

        if is_markdown_rule(line) {
            block_spacing(rows, &mut last_was_paragraph);
            let mut row = Styled::default();
            row.foreground("mdHr", &"─".repeat(layout.width.min(80)));
            rows.push(row.spans, has_newline);
            if index + 1 < lines.len() && !lines[index + 1].is_empty() {
                rows.push(Vec::new(), true);
            }
            index += 1;
            continue;
        }

        if line.is_empty() {
            last_was_paragraph = false;
            if has_newline {
                rows.newline();
            }
            index += 1;
            continue;
        }

        let rendered = render_inline(trimmed, INLINE_TEXT, &MarkdownInlineContext::layout(layout));
        rows.push(rendered.spans, has_newline);
        last_was_paragraph = true;
        index += 1;
    }
}

fn is_markdown_html_block_start(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.starts_with("<!--")
        || trimmed.starts_with("<!DOCTYPE")
        || trimmed.starts_with("<?")
        || trimmed.starts_with("<![CDATA[")
    {
        return true;
    }
    let Some(rest) = trimmed.strip_prefix('<') else {
        return false;
    };
    let rest = rest.strip_prefix('/').unwrap_or(rest);
    let tag = rest
        .chars()
        .take_while(|character| character.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase();
    matches!(
        tag.as_str(),
        "address"
            | "article"
            | "aside"
            | "base"
            | "basefont"
            | "blockquote"
            | "body"
            | "caption"
            | "center"
            | "col"
            | "colgroup"
            | "dd"
            | "details"
            | "dialog"
            | "dir"
            | "div"
            | "dl"
            | "dt"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "frame"
            | "frameset"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "head"
            | "header"
            | "hr"
            | "html"
            | "iframe"
            | "legend"
            | "li"
            | "link"
            | "main"
            | "menu"
            | "menuitem"
            | "nav"
            | "noframes"
            | "ol"
            | "optgroup"
            | "option"
            | "p"
            | "param"
            | "search"
            | "section"
            | "summary"
            | "table"
            | "tbody"
            | "td"
            | "tfoot"
            | "th"
            | "thead"
            | "title"
            | "tr"
            | "track"
            | "ul"
    )
}

fn strip_inline_html_comments(line: &str) -> String {
    let mut output = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(start) = rest.find("<!--") {
        output.push_str(&rest[..start]);
        if let Some(end) = rest[start + 4..].find("-->") {
            rest = &rest[start + 4 + end + 3..];
        } else {
            rest = "";
            break;
        }
    }
    output.push_str(rest);
    output
}

fn parse_reference_definition(line: &str) -> Option<(String, String)> {
    let indentation = line.bytes().take_while(|byte| *byte == b' ').count();
    if indentation > 3 {
        return None;
    }
    let rest = line.get(indentation..)?;
    let rest = rest.strip_prefix('[')?;
    let closing = rest.find(']')?;
    let label = &rest[..closing];
    if label.is_empty() {
        return None;
    }
    let after_label = rest[closing + 1..].strip_prefix(':')?;
    let destination = after_label.trim_start();
    if destination.is_empty() {
        return None;
    }
    let destination = if let Some(rest) = destination.strip_prefix('<') {
        let end = rest.find('>')?;
        &rest[..end]
    } else {
        destination
            .split(|character: char| character.is_whitespace())
            .next()
            .unwrap_or_default()
    };
    if destination.is_empty() {
        return None;
    }
    Some((
        normalize_reference_label(label),
        unescape_markdown(destination),
    ))
}

fn normalize_reference_label(label: &str) -> String {
    label
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn collect_markdown_references(lines: &[&str], layout: &mut MarkdownLayout) -> Vec<bool> {
    let mut definitions = vec![false; lines.len()];
    let mut fence: Option<(char, usize)> = None;
    for (index, line) in lines.iter().enumerate() {
        if let Some((character, minimum_length)) = fence {
            if is_closing_fence(line, character, minimum_length) {
                fence = None;
            }
            continue;
        }
        if let Some((character, minimum_length, _)) = parse_markdown_fence(line) {
            fence = Some((character, minimum_length));
            continue;
        }
        if let Some((label, destination)) = parse_reference_definition(line) {
            layout
                .references
                .entry(label)
                .or_insert(MarkdownReference { destination });
            definitions[index] = true;
        }
    }
    definitions
}

fn parse_markdown_quote_line(line: &str) -> Option<(usize, &str)> {
    let mut cursor = 0;
    let mut depth = 0;
    loop {
        let spaces = line[cursor..]
            .bytes()
            .take_while(|byte| *byte == b' ')
            .count()
            .min(3);
        let marker = cursor + spaces;
        if line.as_bytes().get(marker) != Some(&b'>') {
            break;
        }
        depth += 1;
        cursor = marker + 1;
        if line.as_bytes().get(cursor) == Some(&b' ') {
            cursor += 1;
        }
    }
    (depth > 0).then(|| (depth, &line[cursor..]))
}

fn parse_markdown_list_marker(line: &str) -> Option<MarkdownListMarker<'_>> {
    let indent = line.bytes().take_while(|byte| *byte == b' ').count();
    let rest = &line[indent..];
    let bytes = rest.as_bytes();
    let unordered = (bytes.len() >= 2
        && matches!(bytes[0], b'-' | b'+' | b'*')
        && (bytes[1] == b' ' || bytes[1] == b'\t'))
        || (bytes.len() == 1 && matches!(bytes[0], b'-' | b'+' | b'*'));
    let (ordered, number, marker_end) = if unordered {
        (false, 1, 1)
    } else {
        let digits = bytes
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        let delimiter = bytes.get(digits).copied();
        if digits == 0
            || digits > 9
            || !matches!(delimiter, Some(b'.') | Some(b')'))
            || !bytes
                .get(digits + 1)
                .is_some_and(|byte| *byte == b' ' || *byte == b'\t')
        {
            return None;
        }
        let number = rest[..digits].parse::<u64>().ok()?;
        (true, number, digits + 1)
    };
    let mut content = rest[marker_end..].trim_start_matches([' ', '\t']);
    let mut task = None;
    if let Some(rest) = content
        .strip_prefix("[x]")
        .or_else(|| content.strip_prefix("[X]"))
        && (rest.is_empty() || rest.starts_with([' ', '\t']))
    {
        task = Some(true);
        content = rest.trim_start_matches([' ', '\t']);
    } else if let Some(rest) = content.strip_prefix("[ ]")
        && (rest.is_empty() || rest.starts_with([' ', '\t']))
    {
        task = Some(false);
        content = rest.trim_start_matches([' ', '\t']);
    }
    Some(MarkdownListMarker {
        indent,
        ordered,
        number,
        task,
        content,
    })
}

fn update_markdown_list_stack(
    layout: &mut MarkdownLayout,
    indent: usize,
    ordered: bool,
    start_number: u64,
) -> (usize, u64) {
    while layout
        .lists
        .last()
        .is_some_and(|level| indent < level.indent)
    {
        layout.lists.pop();
    }
    let marker_width = if ordered {
        start_number.to_string().len() + 2
    } else {
        2
    };
    match layout.lists.last() {
        None => layout.lists.push(MarkdownListLevel {
            indent,
            depth: 0,
            ordered,
            next_number: start_number,
            marker_width,
        }),
        Some(level) if indent > level.indent => {
            let depth = level.depth + 1;
            layout.lists.push(MarkdownListLevel {
                indent,
                depth,
                ordered,
                next_number: start_number,
                marker_width,
            });
        }
        Some(level) if indent == level.indent && level.ordered != ordered => {
            let depth = level.depth;
            *layout.lists.last_mut().expect("list level exists") = MarkdownListLevel {
                indent,
                depth,
                ordered,
                next_number: start_number,
                marker_width,
            };
        }
        Some(_) => {}
    }
    let level = layout.lists.last_mut().expect("list level exists");
    let number = level.next_number;
    level.next_number = number.saturating_add(1);
    (level.depth, number)
}

fn render_markdown_list_item(
    marker: MarkdownListMarker<'_>,
    layout: &mut MarkdownLayout,
) -> Vec<Row> {
    let (depth, number) =
        update_markdown_list_stack(layout, marker.indent, marker.ordered, marker.number);
    let bullet = if marker.ordered {
        format!("{number}. ")
    } else {
        "- ".to_owned()
    };
    let task = marker.task.map(|checked| {
        if checked {
            "[x] ".to_owned()
        } else {
            "[ ] ".to_owned()
        }
    });
    let marker_text = format!("{bullet}{}", task.as_deref().unwrap_or_default());
    let marker_width = display_width(&marker_text);
    if let Some(level) = layout.lists.last_mut() {
        level.marker_width = marker_width;
    }
    let indent = "    ".repeat(depth);
    let content_width = layout
        .width
        .saturating_sub(display_width(&indent) + marker_width)
        .max(1);
    let rendered = render_inline(
        marker.content,
        INLINE_TEXT,
        &MarkdownInlineContext::layout(layout),
    );
    wrap_styled(rendered.spans, content_width)
        .into_iter()
        .enumerate()
        .map(|(index, wrapped)| {
            let mut row = Styled::follow(wrapped.carried);
            row.plain(&indent);
            if index == 0 {
                row.foreground("mdListBullet", &marker_text);
            } else {
                row.plain(&" ".repeat(marker_width));
            }
            row.extend_spans(wrapped.spans);
            row.spans
        })
        .collect()
}

fn render_quoted_markdown(
    inner: &str,
    width: usize,
    context: &MarkdownInlineContext<'_>,
) -> Vec<WrappedRow> {
    if let Some(marker) = parse_markdown_list_marker(inner) {
        let bullet = if marker.ordered {
            format!("{}. ", marker.number)
        } else {
            "- ".to_owned()
        };
        let task = marker.task.map(|checked| {
            if checked {
                "[x] ".to_owned()
            } else {
                "[ ] ".to_owned()
            }
        });
        let marker_text = format!("{bullet}{}", task.as_deref().unwrap_or_default());
        let content_width = width.saturating_sub(display_width(&marker_text)).max(1);
        let rendered = render_inline(
            marker.content,
            INLINE_QUOTE | INLINE_ITALIC | INLINE_TEXT,
            context,
        );
        return wrap_styled(rendered.spans, content_width)
            .into_iter()
            .enumerate()
            .map(|(index, wrapped)| {
                let mut row = Styled::follow(wrapped.carried);
                if index == 0 {
                    row.foreground("mdListBullet", &marker_text);
                } else {
                    row.plain(&" ".repeat(display_width(&marker_text)));
                }
                row.extend_spans(wrapped.spans);
                WrappedRow {
                    carried: wrapped.carried,
                    spans: row.spans,
                }
            })
            .collect();
    }
    if let Some((level, heading)) = markdown_heading(inner) {
        let mut style = INLINE_HEADING | INLINE_TEXT | INLINE_BOLD;
        if level == 1 {
            style |= INLINE_UNDERLINE;
        }
        let styled_text = if level >= 3 {
            format!("{} {heading}", "#".repeat(level))
        } else {
            heading.to_owned()
        };
        let rendered = render_inline(&styled_text, style, context);
        return wrap_styled(rendered.spans, width);
    }
    if inner.is_empty() {
        return vec![WrappedRow {
            carried: Style::default(),
            spans: Vec::new(),
        }];
    }
    let rendered = render_inline(inner, INLINE_QUOTE | INLINE_ITALIC | INLINE_TEXT, context);
    wrap_styled(rendered.spans, width)
}

fn is_table_delimiter(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    let trimmed = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let trimmed = trimmed.strip_suffix('|').unwrap_or(trimmed);
    let cells = trimmed.split('|').collect::<Vec<_>>();
    if cells.is_empty() {
        return false;
    }
    cells.iter().all(|cell| {
        let cell = cell.trim();
        let cell = cell.strip_prefix(':').unwrap_or(cell);
        let cell = cell.strip_suffix(':').unwrap_or(cell);
        !cell.is_empty() && cell.chars().all(|character| character == '-')
    })
}

struct MarkdownTable {
    header: Vec<String>,
    rows: Vec<Vec<String>>,
    raw: Vec<String>,
}

fn split_table_row(line: &str) -> Vec<String> {
    let trimmed = line.trim();
    let trimmed = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut in_code = false;
    let mut escaped = false;
    let mut ending_pipe = false;
    for character in trimmed.chars() {
        if escaped {
            if character == '|' {
                current.push('|');
            } else {
                current.push('\\');
                current.push(character);
            }
            escaped = false;
            ending_pipe = false;
            continue;
        }
        if character == '\\' {
            escaped = true;
            continue;
        }
        if character == '`' {
            in_code = !in_code;
        }
        if character == '|' && !in_code {
            cells.push(current.trim().to_owned());
            current.clear();
            ending_pipe = true;
        } else {
            current.push(character);
            ending_pipe = false;
        }
    }
    if escaped {
        current.push('\\');
    }
    if !ending_pipe || !current.trim().is_empty() {
        cells.push(current.trim().to_owned());
    }
    cells
}

fn parse_markdown_table(lines: &[&str], start: usize) -> Option<(MarkdownTable, usize)> {
    if start + 1 >= lines.len() || !is_table_delimiter(lines[start + 1]) {
        return None;
    }
    if !lines[start + 1].contains('|') && !lines[start].contains('|') {
        return None;
    }
    let header = split_table_row(lines[start]);
    if header.is_empty() {
        return None;
    }
    let mut rows = Vec::new();
    let mut raw = vec![lines[start].to_owned(), lines[start + 1].to_owned()];
    let mut index = start + 2;
    while index < lines.len() {
        let line = lines[index];
        if line.trim().is_empty()
            || parse_markdown_fence(line).is_some()
            || markdown_heading(line).is_some()
            || is_markdown_rule(line)
            || parse_markdown_quote_line(line).is_some()
            || parse_markdown_list_marker(line).is_some()
            || !line.contains('|')
        {
            break;
        }
        let mut row = split_table_row(line);
        row.resize(header.len(), String::new());
        rows.push(row);
        raw.push(line.to_owned());
        index += 1;
    }
    Some((MarkdownTable { header, rows, raw }, index - start))
}

/// The painted width of a row's runs.
fn runs_width(spans: &[Span<'static>]) -> usize {
    spans.iter().map(|span| display_width(&span.content)).sum()
}

fn longest_word_width(spans: &[Span<'static>], maximum: usize) -> usize {
    let mut widest = 0;
    let mut word = 0;
    for glyph in glyphs(spans) {
        if !glyph.text.is_empty() && glyph.text.chars().all(char::is_whitespace) {
            widest = widest.max(word);
            word = 0;
        } else {
            word += glyph.width();
        }
    }
    widest.max(word).min(maximum)
}

fn render_markdown_table(
    table: &MarkdownTable,
    width: usize,
    context: &MarkdownInlineContext<'_>,
) -> Vec<Row> {
    let columns = table.header.len();
    if columns == 0 {
        return Vec::new();
    }
    let border_overhead = 3 * columns + 1;
    let available_for_cells = width.saturating_sub(border_overhead);
    if available_for_cells < columns {
        return table
            .raw
            .iter()
            .flat_map(|line| {
                let mut row = Styled::default();
                row.plain(line);
                wrap_styled(row.spans, width)
                    .into_iter()
                    .map(|wrapped| wrapped.spans)
            })
            .collect();
    }
    let rendered_header = table
        .header
        .iter()
        .map(|cell| render_inline(cell, INLINE_TEXT, context).spans)
        .collect::<Vec<_>>();
    let rendered_rows = table
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| render_inline(cell, INLINE_TEXT, context).spans)
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();

    let mut natural_widths = vec![0usize; columns];
    let mut minimum_word_widths = vec![1usize; columns];
    for (index, cell) in rendered_header.iter().enumerate() {
        natural_widths[index] = runs_width(cell);
        minimum_word_widths[index] = longest_word_width(cell, 30).max(1);
    }
    for row in &rendered_rows {
        for (index, cell) in row.iter().enumerate() {
            natural_widths[index] = natural_widths[index].max(runs_width(cell));
            minimum_word_widths[index] =
                minimum_word_widths[index].max(longest_word_width(cell, 30).max(1));
        }
    }

    let mut minimum_widths = minimum_word_widths.clone();
    let mut minimum_cells_width = minimum_widths.iter().sum::<usize>();
    if minimum_cells_width > available_for_cells {
        minimum_widths = vec![1usize; columns];
        let remaining = available_for_cells.saturating_sub(columns);
        if remaining > 0 {
            let total_weight = minimum_word_widths
                .iter()
                .map(|width| width.saturating_sub(1))
                .sum::<usize>();
            let growth = minimum_word_widths
                .iter()
                .map(|width| {
                    let weight = width.saturating_sub(1);
                    (weight * remaining).checked_div(total_weight).unwrap_or(0)
                })
                .collect::<Vec<_>>();
            for (index, width) in minimum_widths.iter_mut().enumerate() {
                *width += growth[index];
            }
            let allocated = growth.iter().sum::<usize>();
            let mut leftover = remaining.saturating_sub(allocated);
            for width in &mut minimum_widths {
                if leftover == 0 {
                    break;
                }
                *width += 1;
                leftover -= 1;
            }
        }
        minimum_cells_width = minimum_widths.iter().sum::<usize>();
    }

    let total_natural_width = natural_widths.iter().sum::<usize>() + border_overhead;
    let column_widths = if total_natural_width <= width {
        natural_widths
            .iter()
            .enumerate()
            .map(|(index, width)| (*width).max(minimum_widths[index]))
            .collect::<Vec<_>>()
    } else {
        let total_grow_potential = natural_widths
            .iter()
            .enumerate()
            .map(|(index, width)| width.saturating_sub(minimum_widths[index]))
            .sum::<usize>();
        let extra_width = available_for_cells.saturating_sub(minimum_cells_width);
        let mut widths = minimum_widths
            .iter()
            .enumerate()
            .map(|(index, minimum)| {
                let natural = natural_widths[index];
                let delta = natural.saturating_sub(*minimum);
                let grow = (delta * extra_width)
                    .checked_div(total_grow_potential)
                    .unwrap_or(0);
                minimum + grow
            })
            .collect::<Vec<_>>();
        let allocated = widths.iter().sum::<usize>();
        let mut remaining = available_for_cells.saturating_sub(allocated);
        while remaining > 0 {
            let mut grew = false;
            for (index, width) in widths.iter_mut().enumerate() {
                if remaining == 0 {
                    break;
                }
                if *width < natural_widths[index] {
                    *width += 1;
                    remaining -= 1;
                    grew = true;
                }
            }
            if !grew {
                break;
            }
        }
        widths
    };

    let mut lines = Vec::new();
    let top = column_widths
        .iter()
        .map(|width| "─".repeat(*width))
        .collect::<Vec<_>>()
        .join("─┬─");
    let mut border = Styled::default();
    border.foreground("mdCodeBlockBorder", &format!("┌─{top}─┐"));
    lines.push(border.spans);
    let header_cells = rendered_header
        .iter()
        .enumerate()
        .map(|(index, cell)| wrap_styled(cell.clone(), column_widths[index]))
        .collect::<Vec<_>>();
    let header_lines = header_cells.iter().map(Vec::len).max().unwrap_or(1);
    let mut carried = Style::default();
    for line_index in 0..header_lines {
        let mut row = Styled::follow(carried);
        row.plain("│ ");
        let mut end = Style::default();
        for (index, cell_lines) in header_cells.iter().enumerate() {
            if index > 0 {
                row.plain(" │ ");
            }
            row.add_modifier(Modifier::BOLD);
            if let Some(cell) = cell_lines.get(line_index) {
                row.extend_spans(cell.spans.clone());
            }
            let text_width = cell_lines
                .get(line_index)
                .map_or(0, |cell| runs_width(&cell.spans));
            // A cell row the wrap cut mid-run keeps its attributes in the padding; a cell that
            // ended its run leaves the style the row carries.
            end = match cell_lines.get(line_index + 1) {
                Some(next) => next.carried.add_modifier(Modifier::BOLD),
                None => row.carried,
            };
            row.resume(end);
            row.plain(&" ".repeat(column_widths[index].saturating_sub(text_width)));
            row.remove_modifier(Modifier::BOLD | Modifier::DIM);
        }
        row.plain(" │");
        carried = end.remove_modifier(Modifier::BOLD | Modifier::DIM);
        lines.push(row.spans);
    }
    let separator = column_widths
        .iter()
        .map(|width| "─".repeat(*width))
        .collect::<Vec<_>>()
        .join("─┼─");
    let mut border = Styled::default();
    border.foreground("mdCodeBlockBorder", &format!("├─{separator}─┤"));
    lines.push(border.spans);
    for (row_index, row) in rendered_rows.iter().enumerate() {
        let cells = row
            .iter()
            .enumerate()
            .map(|(index, cell)| wrap_styled(cell.clone(), column_widths[index]))
            .collect::<Vec<_>>();
        let row_lines = cells.iter().map(Vec::len).max().unwrap_or(1);
        let mut carried = Style::default();
        for line_index in 0..row_lines {
            let mut line = Styled::follow(carried);
            line.plain("│ ");
            let mut end = Style::default();
            for (index, cell_lines) in cells.iter().enumerate() {
                if index > 0 {
                    line.plain(" │ ");
                }
                if let Some(cell) = cell_lines.get(line_index) {
                    line.extend_spans(cell.spans.clone());
                }
                let text_width = cell_lines
                    .get(line_index)
                    .map_or(0, |cell| runs_width(&cell.spans));
                end = match cell_lines.get(line_index + 1) {
                    Some(next) => next.carried,
                    None => line.carried,
                };
                line.resume(end);
                line.plain(&" ".repeat(column_widths[index].saturating_sub(text_width)));
            }
            line.plain(" │");
            carried = end;
            lines.push(line.spans);
        }
        if row_index + 1 < rendered_rows.len() {
            let mut border = Styled::default();
            border.foreground("mdCodeBlockBorder", &format!("├─{separator}─┤"));
            lines.push(border.spans);
        }
    }
    let bottom = column_widths
        .iter()
        .map(|width| "─".repeat(*width))
        .collect::<Vec<_>>()
        .join("─┴─");
    let mut border = Styled::default();
    border.foreground("mdCodeBlockBorder", &format!("└─{bottom}─┘"));
    lines.push(border.spans);
    lines
}

fn highlight_code_line(line: &str, language: &str, in_block_comment: &mut bool) -> Styled {
    let supported = matches!(
        language,
        "rust"
            | "rs"
            | "javascript"
            | "js"
            | "jsx"
            | "typescript"
            | "ts"
            | "tsx"
            | "python"
            | "py"
            | "json"
            | "jsonc"
            | "bash"
            | "sh"
            | "shell"
            | "zsh"
            | "go"
            | "toml"
            | "yaml"
            | "yml"
    );
    if !supported {
        let mut output = Styled::default();
        output.foreground("mdCodeBlock", line);
        return output;
    }

    let hash_comments = matches!(
        language,
        "python" | "py" | "bash" | "sh" | "shell" | "zsh" | "toml" | "yaml" | "yml"
    );
    let slash_comments = matches!(
        language,
        "rust" | "rs" | "javascript" | "js" | "jsx" | "typescript" | "ts" | "tsx" | "jsonc" | "go"
    );
    let mut output = Styled::default();
    let mut cursor = 0;

    while cursor < line.len() {
        let rest = &line[cursor..];
        if *in_block_comment {
            if let Some(end) = rest.find("*/") {
                let token_end = cursor + end + 2;
                output.foreground("syntaxComment", &line[cursor..token_end]);
                cursor = token_end;
                *in_block_comment = false;
            } else {
                output.foreground("syntaxComment", rest);
                break;
            }
            continue;
        }

        if (slash_comments && rest.starts_with("//")) || (hash_comments && rest.starts_with('#')) {
            output.foreground("syntaxComment", rest);
            break;
        }

        if slash_comments && rest.starts_with("/*") {
            if let Some(end) = rest[2..].find("*/") {
                let token_end = cursor + 2 + end + 2;
                output.foreground("syntaxComment", &line[cursor..token_end]);
                cursor = token_end;
            } else {
                output.foreground("syntaxComment", rest);
                *in_block_comment = true;
                break;
            }
            continue;
        }

        let character = rest
            .chars()
            .next()
            .expect("cursor points to a non-empty code suffix");
        if matches!(character, '\'' | '"' | '`') {
            let end = code_string_end(line, cursor, character);
            output.foreground("syntaxString", &line[cursor..end]);
            cursor = end;
            continue;
        }
        if character.is_ascii_digit() {
            let end = cursor
                + rest
                    .char_indices()
                    .take_while(|(_, character)| {
                        character.is_ascii_alphanumeric() || matches!(*character, '_' | '.')
                    })
                    .map(|(_, character)| character.len_utf8())
                    .sum::<usize>();
            output.foreground("syntaxNumber", &line[cursor..end]);
            cursor = end;
            continue;
        }
        if character == '_' || character.is_alphabetic() {
            let end = cursor
                + rest
                    .char_indices()
                    .take_while(|(_, character)| *character == '_' || character.is_alphanumeric())
                    .map(|(_, character)| character.len_utf8())
                    .sum::<usize>();
            let token = &line[cursor..end];
            let color = if code_literal(language, token) {
                "syntaxNumber"
            } else if code_keyword(language, token) {
                "syntaxKeyword"
            } else if token.chars().next().is_some_and(char::is_uppercase) {
                "syntaxType"
            } else {
                let suffix = rest[end - cursor..].trim_start();
                if suffix.starts_with('(') {
                    "syntaxFunction"
                } else {
                    "syntaxVariable"
                }
            };
            output.foreground(color, token);
            cursor = end;
            continue;
        }

        let mut token = String::new();
        token.push(character);
        if matches!(
            character,
            '=' | '+' | '-' | '*' | '/' | '%' | '!' | '<' | '>' | '&' | '|' | '^' | '~'
        ) {
            output.foreground("syntaxOperator", &token);
        } else if character.is_ascii_punctuation() {
            output.foreground("syntaxPunctuation", &token);
        } else {
            output.foreground("mdCodeBlock", &token);
        }
        cursor += character.len_utf8();
    }

    output
}

fn code_string_end(line: &str, start: usize, delimiter: char) -> usize {
    let mut escaped = false;
    for (offset, character) in line[start + delimiter.len_utf8()..].char_indices() {
        if escaped {
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if character == delimiter {
            return start + delimiter.len_utf8() + offset + character.len_utf8();
        }
    }
    line.len()
}

fn code_keyword(language: &str, token: &str) -> bool {
    let words: &[&str] = match language {
        "rust" | "rs" => &[
            "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
            "extern", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move",
            "mut", "pub", "ref", "return", "self", "Self", "static", "struct", "super", "trait",
            "type", "unsafe", "use", "where", "while",
        ],
        "javascript" | "js" | "jsx" | "typescript" | "ts" | "tsx" => &[
            "async",
            "await",
            "break",
            "case",
            "catch",
            "class",
            "const",
            "continue",
            "default",
            "delete",
            "do",
            "else",
            "export",
            "extends",
            "finally",
            "for",
            "from",
            "function",
            "if",
            "import",
            "in",
            "instanceof",
            "let",
            "new",
            "of",
            "return",
            "super",
            "switch",
            "this",
            "throw",
            "try",
            "typeof",
            "var",
            "void",
            "while",
            "yield",
        ],
        "python" | "py" => &[
            "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del",
            "elif", "else", "except", "finally", "for", "from", "global", "if", "import", "in",
            "is", "lambda", "match", "nonlocal", "not", "or", "pass", "raise", "return", "try",
            "while", "with", "yield",
        ],
        "json" | "jsonc" => &[],
        "bash" | "sh" | "shell" | "zsh" => &[
            "case", "do", "done", "elif", "else", "esac", "fi", "for", "function", "if", "in",
            "select", "then", "until", "while",
        ],
        "go" => &[
            "break",
            "case",
            "chan",
            "const",
            "continue",
            "default",
            "defer",
            "else",
            "fallthrough",
            "for",
            "func",
            "go",
            "goto",
            "if",
            "import",
            "interface",
            "map",
            "package",
            "range",
            "return",
            "select",
            "struct",
            "switch",
            "type",
            "var",
        ],
        "toml" | "yaml" | "yml" => &[],
        _ => &[],
    };
    words.contains(&token)
}

fn code_literal(language: &str, token: &str) -> bool {
    match language {
        "rust" | "rs" => matches!(token, "true" | "false"),
        "go" => matches!(token, "true" | "false" | "nil"),
        "javascript" | "js" | "jsx" | "typescript" | "ts" | "tsx" => {
            matches!(token, "true" | "false" | "null" | "undefined")
        }
        "python" | "py" => matches!(token, "True" | "False" | "None"),
        "json" | "jsonc" => matches!(token, "true" | "false" | "null"),
        "toml" => matches!(token, "true" | "false"),
        "yaml" | "yml" => matches!(
            token,
            "true" | "false" | "True" | "False" | "TRUE" | "FALSE" | "null" | "Null" | "NULL"
        ),
        _ => false,
    }
}

fn parse_markdown_fence(line: &str) -> Option<(char, usize, &str)> {
    let indentation = line.bytes().take_while(|byte| *byte == b' ').count();
    if indentation > 3 {
        return None;
    }
    let marker = line.get(indentation..)?;
    let fence_char = marker.chars().next()?;
    if !matches!(fence_char, '`' | '~') {
        return None;
    }
    let fence_len = marker.chars().take_while(|ch| *ch == fence_char).count();
    (fence_len >= 3).then(|| (fence_char, fence_len, marker[fence_len..].trim()))
}

fn is_closing_fence(line: &str, fence_char: char, minimum_len: usize) -> bool {
    let Some((candidate, length, trailing)) = parse_markdown_fence(line) else {
        return false;
    };
    candidate == fence_char && length >= minimum_len && trailing.is_empty()
}

fn is_partial_closing_fence_prefix(line: &str, fence_char: char, minimum_len: usize) -> bool {
    let indentation = line.bytes().take_while(|byte| *byte == b' ').count();
    if indentation > 3 {
        return false;
    }
    let marker = &line[indentation..];
    let marker_len = marker.chars().count();
    marker_len > 0
        && marker_len < minimum_len
        && marker.chars().all(|character| character == fence_char)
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

fn render_inline(text: &str, style: u16, context: &MarkdownInlineContext<'_>) -> Styled {
    let mut rendered = Styled::default();
    let mut cursor = 0;
    let mut drop_leading_space = false;

    while cursor < text.len() {
        let rest = &text[cursor..];

        if let Some(after) = rest.strip_prefix("<!--") {
            let end = after
                .find("-->")
                .map_or(text.len(), |end| cursor + 4 + end + 3);
            drop_leading_space = cursor == 0
                || text[..cursor]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_whitespace);
            cursor = end;
            continue;
        }

        if rest.starts_with('<')
            && let Some((end, label, href)) = parse_markdown_autolink(text, cursor)
        {
            let rendered_label = render_inline(label, style | INLINE_LINK, context);
            push_inline_link(&mut rendered, rendered_label, label, &href, style, context);
            cursor = end;
            drop_leading_space = false;
            continue;
        }

        if rest.starts_with('<')
            && let Some(end) = rest.find('>')
        {
            rendered.push(style, &rest[..=end]);
            cursor += end + 1;
            drop_leading_space = false;
            continue;
        }

        if (rest.starts_with('$') || rest.starts_with("\\(") || rest.starts_with("\\["))
            && let Some(end) = parse_latex_span(text, cursor)
        {
            rendered.push(style, &text[cursor..end]);
            cursor = end;
            drop_leading_space = false;
            continue;
        }

        if rest.starts_with('\\')
            && let Some(escaped) = rest[1..].chars().next()
            && is_markdown_escapable(escaped)
        {
            let escaped_text = &rest[1..1 + escaped.len_utf8()];
            rendered.push(style, escaped_text);
            cursor += 1 + escaped.len_utf8();
            drop_leading_space = false;
            continue;
        }

        if rest.starts_with('`') {
            let delimiter_len = rest.bytes().take_while(|byte| *byte == b'`').count();
            if let Some((content_start, content_end, end)) =
                find_codespan(text, cursor, delimiter_len)
            {
                let mut content = &text[content_start..content_end];
                if content.starts_with(' ')
                    && content.ends_with(' ')
                    && content.chars().any(|character| character != ' ')
                {
                    content = &content[1..content.len() - 1];
                }
                rendered.push(style | INLINE_CODE, content);
                cursor = end;
                drop_leading_space = false;
                continue;
            }
        }

        if rest.starts_with('[')
            && !is_markdown_image_start(text, cursor)
            && let Some((end, label_start, label_end, href)) = parse_markdown_link(text, cursor)
        {
            let label = &text[label_start..label_end];
            let rendered_label = render_inline(label, style | INLINE_LINK, context);
            push_inline_link(&mut rendered, rendered_label, label, &href, style, context);
            cursor = end;
            drop_leading_space = false;
            continue;
        }

        if rest.starts_with('[')
            && !is_markdown_image_start(text, cursor)
            && let Some((end, label_start, label_end, reference)) =
                parse_markdown_reference_link(text, cursor)
            && let Some(reference) = context
                .references
                .get(&normalize_reference_label(&reference))
        {
            let label = &text[label_start..label_end];
            let rendered_label = render_inline(label, style | INLINE_LINK, context);
            push_inline_link(
                &mut rendered,
                rendered_label,
                label,
                &reference.destination,
                style,
                context,
            );
            cursor = end;
            drop_leading_space = false;
            continue;
        }

        if style & INLINE_LINK == 0
            && let Some((end, label, href)) = parse_markdown_bare_autolink(text, cursor)
        {
            let rendered_label = render_inline(label, style | INLINE_LINK, context);
            push_inline_link(&mut rendered, rendered_label, label, &href, style, context);
            cursor = end;
            drop_leading_space = false;
            continue;
        }

        let mut matched = None;
        for (delimiter, added_style) in [
            ("~~", INLINE_STRIKETHROUGH),
            ("**", INLINE_BOLD),
            ("__", INLINE_BOLD),
            ("*", INLINE_ITALIC),
            ("_", INLINE_ITALIC),
        ] {
            if rest.starts_with(delimiter)
                && let Some(end) = find_markdown_closing_delimiter(text, cursor, delimiter)
            {
                let content = &text[cursor + delimiter.len()..end];
                if delimiter == "~~"
                    && (content.is_empty()
                        || content.starts_with(char::is_whitespace)
                        || content.ends_with(char::is_whitespace)
                        || content.ends_with('~'))
                {
                    continue;
                }
                matched = Some((delimiter, added_style, end));
                break;
            }
        }
        if let Some((delimiter, added_style, closing_start)) = matched {
            let content_start = cursor + delimiter.len();
            let content = &text[content_start..closing_start];
            let content = render_inline(content, style | added_style, context);
            rendered.extend(content);
            cursor = closing_start + delimiter.len();
            drop_leading_space = false;
            continue;
        }

        let plain_len = next_inline_special_offset(rest);
        if plain_len > 0 {
            let mut plain = &rest[..plain_len];
            if drop_leading_space && plain.starts_with(char::is_whitespace) {
                plain = plain.trim_start_matches(char::is_whitespace);
            }
            rendered.push(style, plain);
            cursor += plain_len;
            drop_leading_space = false;
            continue;
        }

        let grapheme = rest
            .graphemes(true)
            .next()
            .expect("cursor points to a non-empty Markdown suffix");
        rendered.push(style, grapheme);
        cursor += grapheme.len();
        drop_leading_space = false;
    }

    if drop_leading_space {
        rendered.trim_end();
    }
    rendered
}

fn next_inline_special_offset(text: &str) -> usize {
    if text.starts_with("http://") || text.starts_with("https://") || text.starts_with("www.") {
        return 0;
    }
    for (index, character) in text.char_indices() {
        if matches!(character, '\\' | '`' | '[' | '*' | '_' | '~' | '<' | '$') {
            return index;
        }
        let tail = &text[index..];
        if tail.starts_with("http://") || tail.starts_with("https://") || tail.starts_with("www.") {
            return index;
        }
    }
    text.len()
}

fn push_inline_link(
    output: &mut Styled,
    rendered_label: Styled,
    label: &str,
    href: &str,
    style: u16,
    context: &MarkdownInlineContext<'_>,
) {
    if context.hyperlinks
        && let Some(target) = terminal_hyperlink_target(href)
    {
        output.push_sequence(&format!("\x1b]8;;{target}\x1b\\"));
        output.extend(rendered_label);
        output.push_sequence("\x1b]8;;\x1b\\");
        return;
    }
    output.extend(rendered_label);
    let comparable_href = href.strip_prefix("mailto:").unwrap_or(href);
    if label != href && label != comparable_href {
        output.push(style, " (");
        output.push(style | INLINE_LINK_URL, href);
        output.push(style, ")");
    }
}

fn parse_latex_span(text: &str, start: usize) -> Option<usize> {
    let rest = &text[start..];
    let (opening, closing) = if rest.starts_with("$$") {
        ("$$", "$$")
    } else if rest.starts_with("\\(") {
        ("\\(", "\\)")
    } else if rest.starts_with("\\[") {
        ("\\[", "\\]")
    } else if rest.starts_with('$')
        && rest
            .chars()
            .nth(1)
            .is_some_and(|character| !character.is_whitespace())
    {
        ("$", "$")
    } else {
        return None;
    };
    let content_start = start + opening.len();
    let closing_offset = text[content_start..].find(closing)?;
    let content = &text[content_start..content_start + closing_offset];
    if content.is_empty() || content.contains('\n') {
        return None;
    }
    Some(content_start + closing_offset + closing.len())
}

fn parse_markdown_autolink(text: &str, start: usize) -> Option<(usize, &str, String)> {
    let rest = &text[start..];
    let rest = rest.strip_prefix('<')?;
    let end = rest.find('>')?;
    let inner = &rest[..end];
    if inner.is_empty() || inner.chars().any(char::is_whitespace) {
        return None;
    }
    if terminal_hyperlink_target(inner).is_some() {
        return Some((start + 1 + end + 1, inner, inner.to_owned()));
    }
    if is_email_address(inner) {
        return Some((start + 1 + end + 1, inner, format!("mailto:{inner}")));
    }
    None
}

fn is_email_address(value: &str) -> bool {
    let Some((local, domain)) = value.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !local.chars().any(char::is_whitespace)
        && domain.contains('.')
        && domain
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '.' | '-'))
}

fn parse_markdown_bare_autolink(text: &str, start: usize) -> Option<(usize, &str, String)> {
    if start > 0 {
        let previous = text[..start].chars().next_back()?;
        if !previous.is_whitespace()
            && !matches!(previous, '(' | '[' | '{' | '<' | '"' | '\'' | ',')
        {
            return None;
        }
    }
    let rest = &text[start..];
    let (prefix_len, href_prefix) = if rest.starts_with("https://") {
        (8, "")
    } else if rest.starts_with("http://") {
        (7, "")
    } else if rest.starts_with("www.") {
        (4, "http://")
    } else {
        return None;
    };
    let mut end = prefix_len;
    for (offset, character) in rest[prefix_len..].char_indices() {
        if character.is_whitespace()
            || matches!(character, '<' | '>' | '"' | '`')
            || is_cjk_break_grapheme(&character.to_string())
        {
            break;
        }
        end = prefix_len + offset + character.len_utf8();
    }
    let raw = &rest[..end];
    let trimmed = trim_autolink_suffix(raw);
    if trimmed.len() <= prefix_len {
        return None;
    }
    let end = start + trimmed.len();
    let label = &text[start..end];
    let href = format!("{href_prefix}{label}");
    Some((end, label, href))
}

fn trim_autolink_suffix(raw: &str) -> &str {
    let mut end = raw.len();
    while let Some(character) = raw[..end].chars().next_back() {
        let trim = match character {
            '.' | ',' | ';' | ':' | '!' | '?' => true,
            ')' => raw[..end].matches(')').count() > raw[..end].matches('(').count(),
            ']' => raw[..end].matches(']').count() > raw[..end].matches('[').count(),
            '}' => raw[..end].matches('}').count() > raw[..end].matches('{').count(),
            _ => false,
        };
        if !trim {
            break;
        }
        end -= character.len_utf8();
    }
    &raw[..end]
}

fn parse_markdown_reference_link(
    text: &str,
    start: usize,
) -> Option<(usize, usize, usize, String)> {
    let label_start = start + 1;
    let label_end = find_markdown_closing_bracket(text, label_start)?;
    let after = &text[label_end + 1..];
    if after.starts_with('(') {
        return None;
    }
    if after.starts_with('[') {
        let reference_end = find_markdown_closing_bracket(text, label_end + 2)?;
        let reference = &text[label_end + 2..reference_end];
        let reference = if reference.is_empty() {
            text[label_start..label_end].to_owned()
        } else {
            reference.to_owned()
        };
        return Some((reference_end + 1, label_start, label_end, reference));
    }
    Some((
        label_end + 1,
        label_start,
        label_end,
        text[label_start..label_end].to_owned(),
    ))
}

fn find_markdown_closing_bracket(text: &str, start: usize) -> Option<usize> {
    let mut cursor = start;
    let mut depth = 0;
    while cursor < text.len() {
        let rest = &text[cursor..];
        if let Some(stripped) = rest.strip_prefix('\\') {
            cursor += 1 + stripped.chars().next().map_or(0, char::len_utf8);
            continue;
        }
        let character = rest
            .chars()
            .next()
            .expect("cursor points to a non-empty Markdown suffix");
        match character {
            '[' => depth += 1,
            ']' => {
                if depth == 0 {
                    return Some(cursor);
                }
                depth -= 1;
            }
            _ => {}
        }
        cursor += character.len_utf8();
    }
    None
}

fn is_markdown_escapable(character: char) -> bool {
    character.is_ascii_punctuation()
}

fn find_codespan(text: &str, start: usize, delimiter_len: usize) -> Option<(usize, usize, usize)> {
    let content_start = start + delimiter_len;
    let mut cursor = content_start;
    while cursor < text.len() {
        let relative = text[cursor..].find('`')?;
        let candidate = cursor + relative;
        let run_len = text[candidate..]
            .bytes()
            .take_while(|byte| *byte == b'`')
            .count();
        if run_len == delimiter_len {
            return Some((content_start, candidate, candidate + delimiter_len));
        }
        cursor = candidate + run_len;
    }
    None
}

fn find_markdown_closing_delimiter(text: &str, start: usize, delimiter: &str) -> Option<usize> {
    if is_escaped_markdown_position(text, start) {
        return None;
    }
    let delimiter_char = delimiter.chars().next()?;
    let opener_end = start + delimiter.len();
    let opening_next = text[opener_end..].chars().next()?;
    if opening_next.is_whitespace()
        || (delimiter_char == '_'
            && text[..start]
                .chars()
                .next_back()
                .is_some_and(char::is_alphanumeric))
    {
        return None;
    }

    let mut cursor = opener_end;
    while cursor < text.len() {
        let character = text[cursor..].chars().next()?;
        if character == '\\' {
            cursor += character.len_utf8();
            if let Some(escaped) = text[cursor..].chars().next() {
                cursor += escaped.len_utf8();
            }
            continue;
        }

        if character == '`' {
            let code_delimiter_len = text[cursor..]
                .bytes()
                .take_while(|byte| *byte == b'`')
                .count();
            if let Some((_, _, end)) = find_codespan(text, cursor, code_delimiter_len) {
                cursor = end;
            } else {
                cursor += code_delimiter_len;
            }
            continue;
        }

        if character == '['
            && !is_markdown_image_start(text, cursor)
            && let Some((end, _, _, _)) = parse_markdown_link(text, cursor)
        {
            cursor = end;
            continue;
        }

        if character == delimiter_char {
            let run_len = text[cursor..]
                .chars()
                .take_while(|character| *character == delimiter_char)
                .map(char::len_utf8)
                .sum::<usize>();
            if run_len >= delimiter.len() {
                if delimiter.len() == 1 && run_len > 1 {
                    cursor += run_len;
                    continue;
                }
                let close_start = if run_len > delimiter.len() {
                    cursor + run_len - delimiter.len()
                } else {
                    cursor
                };
                let preceding = text[..close_start].chars().next_back();
                let following = text[close_start + delimiter.len()..].chars().next();
                let invalid_underscore_boundary =
                    delimiter_char == '_' && following.is_some_and(char::is_alphanumeric);
                if close_start > opener_end
                    && preceding.is_some_and(|character| !character.is_whitespace())
                    && !invalid_underscore_boundary
                {
                    return Some(close_start);
                }
                cursor += run_len;
                continue;
            }
        }

        cursor += character.len_utf8();
    }
    None
}

fn is_escaped_markdown_position(text: &str, position: usize) -> bool {
    text[..position]
        .chars()
        .rev()
        .take_while(|character| *character == '\\')
        .count()
        % 2
        == 1
}

fn is_markdown_image_start(text: &str, bracket_start: usize) -> bool {
    bracket_start > 0
        && text[..bracket_start].ends_with('!')
        && !is_escaped_markdown_position(text, bracket_start - 1)
}

fn parse_markdown_link(text: &str, start: usize) -> Option<(usize, usize, usize, String)> {
    let mut cursor = start + 1;
    let mut bracket_depth = 1usize;
    let mut label_end = None;
    while cursor < text.len() {
        let character = text[cursor..].chars().next()?;
        if character == '\\' {
            cursor += character.len_utf8();
            if let Some(escaped) = text[cursor..].chars().next() {
                cursor += escaped.len_utf8();
            }
            continue;
        }
        match character {
            '[' => bracket_depth += 1,
            ']' => {
                bracket_depth -= 1;
                if bracket_depth == 0 {
                    label_end = Some(cursor);
                    break;
                }
            }
            '\n' => return None,
            _ => {}
        }
        cursor += character.len_utf8();
    }
    let label_end = label_end?;
    if text[label_end..].chars().next()? != ']' || !text[label_end + 1..].starts_with('(') {
        return None;
    }

    let destination_start = label_end + 2;
    cursor = destination_start;
    let mut paren_depth = 1usize;
    let mut destination_end = None;
    while cursor < text.len() {
        let character = text[cursor..].chars().next()?;
        if character == '\\' {
            cursor += character.len_utf8();
            if let Some(escaped) = text[cursor..].chars().next() {
                cursor += escaped.len_utf8();
            }
            continue;
        }
        match character {
            '(' => paren_depth += 1,
            ')' => {
                paren_depth -= 1;
                if paren_depth == 0 {
                    destination_end = Some(cursor);
                    break;
                }
            }
            '\n' => return None,
            _ => {}
        }
        cursor += character.len_utf8();
    }
    let destination_end = destination_end?;
    let raw_destination = text[destination_start..destination_end].trim();
    let destination = if let Some(angled) = raw_destination.strip_prefix('<') {
        let close = angled.find('>')?;
        &angled[..close]
    } else {
        let mut url_end = raw_destination.len();
        let mut nested_parens = 0usize;
        for (index, character) in raw_destination.char_indices() {
            match character {
                '(' => nested_parens += 1,
                ')' if nested_parens > 0 => nested_parens -= 1,
                character if character.is_whitespace() && nested_parens == 0 => {
                    url_end = index;
                    break;
                }
                _ => {}
            }
        }
        &raw_destination[..url_end]
    };
    let href = unescape_markdown(destination.trim());
    if href.is_empty() {
        return None;
    }

    Some((destination_end + 1, start + 1, label_end, href))
}

fn unescape_markdown(text: &str) -> String {
    let mut unescaped = String::with_capacity(text.len());
    let mut cursor = 0;
    while cursor < text.len() {
        let character = text[cursor..]
            .chars()
            .next()
            .expect("cursor points to a non-empty Markdown suffix");
        if character == '\\'
            && let Some(escaped) = text[cursor + 1..].chars().next()
            && is_markdown_escapable(escaped)
        {
            unescaped.push(escaped);
            cursor += 1 + escaped.len_utf8();
        } else {
            unescaped.push(character);
            cursor += character.len_utf8();
        }
    }
    unescaped
}

fn markdown_heading(line: &str) -> Option<(usize, &str)> {
    let indentation = line.bytes().take_while(|byte| *byte == b' ').count();
    if indentation > 3 {
        return None;
    }
    let rest = line.get(indentation..)?;
    let level = rest.bytes().take_while(|byte| *byte == b'#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let suffix = rest.get(level..)?;
    if suffix
        .chars()
        .next()
        .is_some_and(|character| !character.is_whitespace())
    {
        return None;
    }
    Some((level, suffix.trim()))
}

fn is_markdown_rule(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.len() < 3 {
        return false;
    }
    let Some(marker) = trimmed.chars().next() else {
        return false;
    };
    matches!(marker, '-' | '*' | '_') && trimmed.chars().all(|character| character == marker)
}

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
mod tests {
    use super::*;
    use crate::widgets::{
        equivalence::{assert_same_lines, assert_same_rows},
        markdown_legacy,
        text::{from_ansi, to_ansi, wrap_ansi},
    };

    fn init_test_theme() {
        crate::widgets::init_test_theme();
    }

    /// The rows the frozen ANSI renderer produced, wrapped the way the transcript wraps them.
    fn legacy_rows(text: &str, width: usize) -> Vec<String> {
        crate::wrap_text(&markdown_legacy::render_markdown(text, width), width)
    }

    /// The ANSI the transcript composes for a segment: its rows, then the fence closer it left open.
    fn rendered_ansi(text: &str, width: usize) -> String {
        let mut layout = MarkdownLayout::default();
        let rendered = markdown_lines(text, &mut layout, width);
        let mut ansi = to_ansi(&rendered.lines);
        if rendered.ends_with_newline {
            ansi.push('\n');
        }
        let mut closer = Vec::new();
        close_layout(&mut closer, &layout, ansi.ends_with('\n'));
        ansi.push_str(&to_ansi(&closer));
        ansi
    }

    /// The rows the transcript paints: rendered, serialized, wrapped again, and ingested.
    fn shown_rows(text: &str, width: usize) -> Vec<Line<'static>> {
        wrap_ansi(&rendered_ansi(text, width), width)
    }

    /// Asserts the new rows paint the cells the frozen ANSI renderer's rows painted.
    ///
    /// Both sides are ingested first: the transcript paints what it parsed back out of the wrapped
    /// rows, so that is the form whose cells the screen shows.
    #[track_caller]
    fn assert_same_cells(label: &str, text: &str, width: usize) {
        init_test_theme();
        let row_width = u16::try_from(width).expect("test widths fit a screen row");
        let legacy = from_ansi(&legacy_rows(text, width).join("\n"));
        assert_same_lines(label, &shown_rows(text, width), &legacy, row_width);
    }

    /// Every oracle document, checked at the widths the transcript renders at.
    const ORACLE_WIDTHS: [usize; 3] = [40, 80, 120];

    fn assert_oracle(label: &str, text: &str) {
        for width in ORACLE_WIDTHS {
            assert_same_cells(&format!("{label} at {width} columns"), text, width);
        }
    }

    #[test]
    fn headings_render_the_same_cells_as_the_frozen_renderer() {
        assert_oracle(
            "headings",
            "# Top\n\n## Section\n\n### Subsection\n\n#### Detail\n\n##### Deeper\n\n###### Deepest\n\nText after the headings.\n",
        );
    }

    #[test]
    fn lists_render_the_same_cells_as_the_frozen_renderer() {
        assert_oracle(
            "plain and nested lists",
            "- first item\n- second item with enough words to wrap when the terminal is narrow\n  - nested item\n  - another nested item\n- third item\n\n- [x] finished task\n- [ ] pending task\n",
        );
    }

    #[test]
    fn ordered_lists_render_the_same_cells_as_the_frozen_renderer() {
        assert_oracle(
            "ordered lists",
            "1. first\n2. second\n3. third with a longer body that has to wrap at the narrow width\n\n1. parent\n    1. child one\n    2. child two\n",
        );
    }

    #[test]
    fn quoted_blocks_render_the_same_cells_as_the_frozen_renderer() {
        assert_oracle(
            "quoted blocks",
            "> a quoted line that runs long enough to wrap at the narrow width\n> > nested quote\n>\n> - quoted list item\n> ## quoted heading\n",
        );
    }

    #[test]
    fn fenced_code_renders_the_same_cells_as_the_frozen_renderer() {
        assert_oracle(
            "fenced rust",
            "```rust\nfn main() {\n    // comment\n    let value = 42;\n    println!(\"{value}\");\n}\n```\n",
        );
        assert_oracle(
            "fenced python",
            "```python\ndef total(items):\n    # sum them\n    return sum(items)\n```\n",
        );
        assert_oracle(
            "fenced bash",
            "```bash\n#!/bin/bash\nset -e\necho \"hello world\"\n```\n",
        );
        assert_oracle(
            "fenced json",
            "```json\n{\"key\": true, \"value\": null}\n```\n",
        );
        assert_oracle(
            "fenced go",
            "```go\nfunc main() {\n\tfmt.Println(\"hi\")\n}\n```\n",
        );
        assert_oracle("unlabelled fence", "```\nplain text in a fence\n```\n");
        assert_oracle("unknown language", "```brainfuck\n+++[->++<]\n```\n");
    }

    #[test]
    fn inline_code_renders_the_same_cells_as_the_frozen_renderer() {
        assert_oracle(
            "inline code",
            "run `cargo test -p vanora-tui` and ``a ` b`` and `x` before the line ends\n",
        );
    }

    #[test]
    fn emphasis_renders_the_same_cells_as_the_frozen_renderer() {
        assert_oracle(
            "emphasis",
            "**bold** *italic* ~~struck~~ __bold__ _italic_ **mixed *nested* text** and plain\n",
        );
    }

    #[test]
    fn links_render_the_same_cells_as_the_frozen_renderer() {
        assert_oracle(
            "links",
            "See [the docs](https://example.com/docs) and [ref][docs] and <https://example.com> and https://example.com/bare.\n\n[docs]: https://example.com/reference\n",
        );
        assert_oracle(
            "label only link",
            "[https://example.com/label](https://example.com/label) and [other](https://example.com/other)\n",
        );
        assert_oracle(
            "link label that wraps",
            "Read [the transcript rendering guide for wrapping widths](https://example.com/guide) and then continue.\n",
        );
    }

    #[test]
    fn hyperlinks_keep_the_same_cells_as_the_frozen_renderer() {
        init_test_theme();
        let references = BTreeMap::new();
        let context = MarkdownInlineContext {
            references: &references,
            hyperlinks: true,
        };
        for text in [
            "see [the docs](https://example.com/docs) here",
            "<https://example.com>",
            "a <me@example.com> b",
            "https://example.com/bare",
            "[docs][d]",
        ] {
            let ours = render_inline(text, INLINE_TEXT, &context);
            let line = text::line(ours.spans);
            let legacy = markdown_legacy::render_inline_text(text, true);
            let width = 60;
            assert_same_rows(
                &format!("hyperlink {text:?}"),
                std::slice::from_ref(&line),
                &crate::wrap_text(&legacy, width),
                u16::try_from(width).expect("width fits"),
            );
        }
    }

    #[test]
    fn escapes_render_the_same_cells_as_the_frozen_renderer() {
        assert_oracle(
            "escapes",
            "\\*not italic\\* and \\`not code\\` and a\\\\b and \\[brackets\\] and \\#not a heading\n",
        );
    }

    #[test]
    fn hard_wrapped_paragraphs_render_the_same_cells_as_the_frozen_renderer() {
        assert_oracle(
            "paragraph",
            "The agent keeps working on the transcript render path and reports progress on wrapping, spacing, and the fence borders it draws around code.\n\nA second paragraph with a supercalifragilisticexpialidocious-and-even-longer-word-that-must-break inside it.\n",
        );
    }

    #[test]
    fn cjk_text_renders_the_same_cells_as_the_frozen_renderer() {
        assert_oracle(
            "cjk",
            "日本語の文章です。これはラップの確認のための長い行です。\n\nmixed 日本語 and latin text that has to wrap at the narrow width\n",
        );
    }

    #[test]
    fn unterminated_fences_render_the_same_cells_as_the_frozen_renderer() {
        assert_oracle(
            "unterminated fence",
            "```rust\nfn main() {\n    let value = 1;\n",
        );
    }

    #[test]
    fn partial_closing_fences_render_the_same_cells_as_the_frozen_renderer() {
        assert_oracle("partial closing fence", "```rust\nfn main() {}\n``");
        assert_oracle(
            "partial closing fence then text",
            "```rust\nfn main() {}\n``",
        );
    }

    #[test]
    fn empty_documents_render_the_same_cells_as_the_frozen_renderer() {
        assert_oracle("empty document", "");
        assert_oracle("one newline", "\n");
        assert_oracle("blank lines", "\n\n\n");
        assert_oracle("whitespace only", "   \n");
    }

    #[test]
    fn tables_render_the_same_cells_as_the_frozen_renderer() {
        assert_oracle(
            "table",
            "| Name | Quantity |\n| --- | ---: |\n| apple | 3 |\n| pear | 120 |\n",
        );
        assert_oracle(
            "table with inline markup",
            "| Key | Value |\n| --- | --- |\n| `code` | **bold** |\n| [link](https://example.com) | plain text that is long enough to wrap |\n",
        );
    }

    #[test]
    fn html_and_latex_blocks_render_the_same_cells_as_the_frozen_renderer() {
        assert_oracle(
            "html block",
            "<div>\n*not italic*\n</div>\n\n<!-- hidden comment -->\n\nvisible text\n",
        );
        assert_oracle("latex block", "$$\na_b^2\n$$\n\ntext with $a_b$ inline\n");
    }

    /// The wrapper has to produce the rows `wrap_text` produces, at the width markdown wraps at.
    ///
    /// Hyperlink labels are left out here: a label is one cell for `paint_row` and plain graphemes
    /// once ingested, so the hyperlink oracle compares those rows through the ingest instead.
    #[test]
    fn wrap_styled_keeps_the_rows_wrap_text_builds() {
        init_test_theme();
        let samples = [
            ("plain", "alpha beta gamma delta"),
            ("styled", "\x1b[4;38;5;3malpha beta\x1b[0m gamma"),
            ("long word", "\x1b[38;5;3mabc supercalifragilistic\x1b[0m"),
            ("cjk", "日本語の文章です"),
            ("mixed cjk", "abc 日本語 def"),
            ("trailing space", "ab  cd "),
            ("leading space", "  ab"),
            ("multiple spaces", "a  b   c"),
            ("wide grapheme", "😀😀😀"),
            ("single word", "abcdefgh"),
        ];
        for (label, ansi) in samples {
            for width in 1..=12usize {
                let line = from_ansi(ansi).into_iter().next().expect("one row");
                let rows = wrap_styled(line.spans, width)
                    .into_iter()
                    .map(|wrapped| text::line(wrapped.spans))
                    .collect::<Vec<_>>();
                assert_same_rows(
                    &format!("wrap {label} at {width}"),
                    &rows,
                    &crate::wrap_text(ansi, width),
                    u16::try_from(width).expect("width fits"),
                );
            }
        }
    }

    fn strip_terminal_sequences(text: &str) -> String {
        let mut stripped = String::new();
        let mut cursor = 0;
        while cursor < text.len() {
            let rest = &text[cursor..];
            if let Some(sequence_len) = terminal_escape_sequence_len(rest) {
                cursor += sequence_len;
                continue;
            }
            let grapheme = rest
                .graphemes(true)
                .next()
                .expect("cursor points to a non-empty text suffix");
            stripped.push_str(grapheme);
            cursor += grapheme.len();
        }
        stripped
    }

    fn plain_lines(text: &str) -> Vec<String> {
        strip_terminal_sequences(text)
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn render_markdown_text(text: &str, width: usize) -> String {
        init_test_theme();
        rendered_ansi(text, width)
    }

    #[test]
    fn markdown_tables_render_pi_boxes_and_wrap_cells() {
        let rendered = render_markdown_text(
            "| Name | Quantity |\n| --- | ---: |\n| apple | 3 |\n| pear | 120 |\n",
            32,
        );
        let lines = plain_lines(&rendered);
        assert!(lines[0].starts_with("┌─"), "{lines:?}");
        assert!(lines[1].starts_with("│ Name"), "{lines:?}");
        assert!(lines.iter().any(|line| line.starts_with("├─")), "{lines:?}");
        assert!(lines.iter().any(|line| line.contains("apple")), "{lines:?}");
        assert!(
            lines.last().is_some_and(|line| line.starts_with("└─")),
            "{lines:?}"
        );
        for line in &lines {
            assert!(
                display_width(line) <= 32,
                "table line {line:?} exceeds width"
            );
        }
    }

    #[test]
    fn markdown_task_lists_render_checkboxes() {
        let rendered = render_markdown_text("- [x] finished\n- [ ] pending\n", 24);
        let lines = plain_lines(&rendered);
        assert_eq!(lines, ["- [x] finished", "- [ ] pending"]);
    }

    #[test]
    fn markdown_nested_lists_and_quotes_use_pi_prefixes() {
        let rendered = render_markdown_text("- parent\n  - child\n", 24);
        let lines = plain_lines(&rendered);
        assert_eq!(lines, ["- parent", "    - child"]);

        let rendered = render_markdown_text("> outer\n> > inner\n", 24);
        let lines = plain_lines(&rendered);
        assert_eq!(lines, ["│ outer", "│ │ inner"]);
    }

    #[test]
    fn markdown_reference_links_resolve_and_definitions_are_hidden() {
        init_test_theme();
        let mut references = BTreeMap::new();
        references.insert(
            "docs".to_owned(),
            MarkdownReference {
                destination: "https://example.com/docs".to_owned(),
            },
        );
        let context = MarkdownInlineContext {
            references: &references,
            hyperlinks: false,
        };
        let rendered = render_inline("[documentation][docs]", INLINE_TEXT, &context);
        let lines = vec![text::line(rendered.spans)];
        assert_eq!(
            strip_terminal_sequences(&to_ansi(&lines)),
            "documentation (https://example.com/docs)"
        );

        let rendered = render_markdown_text("See [docs][d].\n\n[d]: https://example.com\n", 80);
        assert!(!rendered.contains("[d]:"));
        assert!(strip_terminal_sequences(&rendered).contains("docs"));
    }

    #[test]
    fn markdown_bare_urls_autolink_and_hide_comments() {
        init_test_theme();
        let empty = BTreeMap::new();
        let context = MarkdownInlineContext {
            references: &empty,
            hyperlinks: false,
        };
        let rendered = render_inline(
            "see https://example.com. <!-- hidden -->",
            INLINE_TEXT,
            &context,
        );
        let lines = vec![text::line(rendered.spans)];
        let plain = strip_terminal_sequences(&to_ansi(&lines));
        assert_eq!(plain, "see https://example.com.");
        assert!(!plain.contains("hidden"));

        let rendered = render_inline(
            "https://example.com",
            INLINE_TEXT,
            &MarkdownInlineContext {
                references: &empty,
                hyperlinks: true,
            },
        );
        let lines = vec![text::line(rendered.spans)];
        let hyperlinked = to_ansi(&lines);
        assert!(hyperlinked.contains("\x1b]8;;https://example.com\x1b\\"));
    }

    #[test]
    fn markdown_latex_and_partial_code_fences_are_literal() {
        let rendered = render_markdown_text("$a_b^2$\n", 80);
        assert_eq!(plain_lines(&rendered), ["$a_b^2$"]);

        let rendered = render_markdown_text("```rust\nfn main() {}\n``", 80);
        let lines = plain_lines(&rendered);
        assert_eq!(lines, ["```rust", "  fn main() {}", "```"]);
    }

    #[test]
    fn markdown_block_spacing_and_html_latex_blocks_are_literal() {
        let rendered = render_markdown_text("paragraph\n### Heading\n", 80);
        assert_eq!(plain_lines(&rendered), ["paragraph", "", "### Heading"]);

        let rendered = render_markdown_text("<div>\n*not italic*\n</div>\n", 80);
        assert_eq!(plain_lines(&rendered), ["<div>", "*not italic*", "</div>"]);

        let rendered = render_markdown_text("$$\na_b\n$$\n", 80);
        assert_eq!(plain_lines(&rendered), ["$$", "a_b", "$$"]);
    }

    #[test]
    fn markdown_images_render_as_plain_text_without_network_access() {
        let rendered = render_markdown_text(
            "before ![alt text](https://example.com/image.png) after\n",
            18,
        );
        let plain = plain_lines(&rendered).join("");
        assert!(
            plain.contains("![alt text](https://example.com/image.png)"),
            "{plain}"
        );
        assert!(
            !plain.contains("\x1b]8;;"),
            "image syntax must not become a hyperlink"
        );
    }
}
