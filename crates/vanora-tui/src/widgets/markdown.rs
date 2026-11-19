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
                    push_inline_rows(rows, rendered.spans, has_newline);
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
            row.plain(&crate::preferences::markdown_code_block_indent());
            row.extend(highlighted);
            rows.push(row.spans, has_newline);
            index += 1;
            continue;
        }

        if let Some((fence_char, fence_len, language)) = parse_markdown_fence(line) {
            let language_name = language
                .split(|character: char| character.is_whitespace() || character == ',')
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();
            // Only a fence completed in this segment can be replaced; an incomplete or
            // unsupported one keeps the streaming code-block path below.
            if language_name == "mermaid"
                && let Some(close_index) =
                    fence_closer_index(&lines, index + 1, fence_char, fence_len)
                && let Some(rendered) = mermaid::render(
                    &lines[index + 1..close_index].join("\n"),
                    layout
                        .width
                        .saturating_sub(display_width(&crate::preferences::markdown_code_block_indent())),
                )
            {
                block_spacing(rows, &mut last_was_paragraph);
                layout.lists.clear();
                let close_has_newline = close_index + 1 < lines.len();
                let count = rendered.len();
                let code_indent = crate::preferences::markdown_code_block_indent();
                for (row_index, line) in rendered.into_iter().enumerate() {
                    let mut row = Styled::default();
                    row.plain(&code_indent);
                    row.extend_spans(line.spans);
                    rows.push(row.spans, row_index + 1 < count || close_has_newline);
                }
                if close_index + 1 < lines.len() && !lines[close_index + 1].is_empty() {
                    rows.push(Vec::new(), true);
                }
                index = close_index + 1;
                continue;
            }
            block_spacing(rows, &mut last_was_paragraph);
            let opening = format!("```{language}");
            let mut row = Styled::default();
            row.foreground("mdCodeBlockBorder", &opening);
            rows.push(row.spans, has_newline);
            layout.lists.clear();
            layout.fence = Some(MarkdownFenceLayout {
                character: fence_char,
                minimum_length: fence_len,
                language: language_name,
                in_block_comment: false,
            });
            index += 1;
            continue;
        }

        let tail = lines[index..].join("\n");
        if let Some(block) = parse_latex_block(&tail) {
            block_spacing(rows, &mut last_was_paragraph);
            layout.lists.clear();
            let rendered = if block.pending {
                None
            } else {
                render_latex(&block.source, true)
            };
            let end_index = index + block.lines - 1;
            let block_has_newline = end_index + 1 < lines.len();
            // A 2D layout cannot be wrapped row by row; pi keeps the source when it does not fit.
            let text = match rendered {
                Some(rendered)
                    if rendered
                        .split('\n')
                        .all(|line| display_width(line) <= layout.width) =>
                {
                    rendered
                }
                _ => block.raw.trim().to_owned(),
            };
            let rendered_lines = text.split('\n').collect::<Vec<_>>();
            for (index, line) in rendered_lines.iter().enumerate() {
                let mut row = Styled::default();
                row.plain(line);
                rows.push(
                    row.spans,
                    index + 1 < rendered_lines.len() || block_has_newline,
                );
            }
            if block_has_newline && !lines[end_index + 1].is_empty() {
                rows.push(Vec::new(), true);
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
            push_inline_rows(rows, rendered.spans, has_newline);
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
        push_inline_rows(rows, rendered.spans, has_newline);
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

/// Highlights one output line as `language`, carrying block-comment state across rows.
///
/// This is the fence highlighter the markdown renderer uses, exposed for the tool card's read
/// preview. A language outside the highlighter's set falls back to plain code styling.
pub(crate) fn highlight_tool_line(
    language: &str,
    line: &str,
    in_block_comment: &mut bool,
) -> Vec<Span<'static>> {
    highlight_code_line(line, language, in_block_comment).spans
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

fn fence_closer_index(
    lines: &[&str],
    start: usize,
    fence_char: char,
    minimum_len: usize,
) -> Option<usize> {
    (start..lines.len()).find(|&index| is_closing_fence(lines[index], fence_char, minimum_len))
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
            && let Some(span) = parse_latex_span(text, cursor)
        {
            let (end, rendered_formula) = match span {
                LatexSpan::Formula { end, source } => (end, render_latex(source, false)),
                LatexSpan::Literal { end } => (end, None),
            };
            match rendered_formula {
                Some(formula) => rendered.push(style, &formula),
                None => rendered.push(style, &text[cursor..end]),
            }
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

/// The characters pi's LaTeX renderer uses to carry a layout node and a protected space.
///
/// An expression renders to one string; the markers in it name the nodes of the private-use
/// plane, so a rendered formula can sit inside a larger expression until the layout resolves it.
const LATEX_LAYOUT_MARKER_START: char = '\u{f0000}';
const LATEX_LAYOUT_MARKER_END: char = '\u{f0001}';
const LATEX_PROTECTED_SPACE: char = '\u{f0002}';
const LATEX_NAMED_OPERATOR_START: char = '\u{f0004}';
const LATEX_NAMED_OPERATOR_END: char = '\u{f0005}';
/// The marker a negative spacing command leaves behind for the caller to trim.
const LATEX_NEGATIVE_SPACE: &str = "\u{0}";

/// A node pi stacks into rows when the expression does not fit on one line.
enum LatexLayoutNode {
    Fraction {
        numerator: String,
        denominator: String,
    },
    Operator {
        operator: String,
        lower: Option<String>,
        upper: Option<String>,
    },
    Script {
        lower: Option<String>,
        upper: Option<String>,
    },
    Matrix {
        lines: Vec<String>,
        baseline: usize,
    },
}

/// One rendered block: the rows, their painted width, and the first row the expression sits on.
struct LatexLayout {
    lines: Vec<String>,
    width: usize,
    baseline: usize,
}

/// The lower limit style of an operator, which pi brackets inline and subscripts on display.
enum LatexLowerStyle {
    Bracket,
    Script,
}

/// Renders a LaTeX expression the way pi's terminal renderer does.
///
/// Returns `None` for syntax pi does not support, which the caller answers by keeping the source.
fn render_latex(source: &str, display: bool) -> Option<String> {
    let characters = source.chars().collect::<Vec<_>>();
    let mut nodes = Vec::new();
    let mut parser = LatexParser::new(&characters, &mut nodes, display);
    let rendered = parser.render()?;
    if nodes.is_empty() {
        return Some(rendered.replace(LATEX_PROTECTED_SPACE, " "));
    }
    let layout = latex_render_layout(&rendered, &nodes);
    // The layout centers every row, so the shared indentation is what the narrowest row needs.
    let indentation = layout
        .lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.chars().count() - line.trim_start().chars().count())
        .min();
    let lines = match indentation {
        Some(indentation) => layout
            .lines
            .iter()
            .map(|line| {
                line.chars()
                    .skip(indentation)
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>(),
        None => vec![String::new(); layout.lines.len()],
    };
    Some(
        lines
            .join("\n")
            .trim_end()
            .replace(LATEX_PROTECTED_SPACE, " "),
    )
}

/// The parser pi runs over an expression, mirroring its command, script, and environment handling.
struct LatexParser<'source, 'nodes> {
    source: &'source [char],
    position: usize,
    nodes: &'nodes mut Vec<LatexLayoutNode>,
    display: bool,
    supported: bool,
    stack_fractions: bool,
    script_depth: usize,
}

impl<'source, 'nodes> LatexParser<'source, 'nodes> {
    fn new(
        source: &'source [char],
        nodes: &'nodes mut Vec<LatexLayoutNode>,
        display: bool,
    ) -> Self {
        Self {
            source,
            position: 0,
            nodes,
            display,
            supported: true,
            stack_fractions: true,
            script_depth: 0,
        }
    }

    fn render(&mut self) -> Option<String> {
        let rendered = self.parse_sequence(None);
        if !self.supported || self.position != self.source.len() {
            return None;
        }
        Some(latex_normalize_output(&rendered))
    }

    fn at(&self, index: usize) -> Option<char> {
        self.source.get(index).copied()
    }

    fn parse_sequence(&mut self, end_character: Option<char>) -> String {
        let mut result = String::new();
        while self.position < self.source.len() {
            let character = self.source[self.position];
            if end_character == Some(character) {
                self.position += 1;
                return result;
            }
            if character == '}' {
                self.supported = false;
                return result;
            }
            if character == '{' {
                self.position += 1;
                let inner = self.parse_sequence(Some('}'));
                result.push_str(&inner);
                continue;
            }
            if character == '\\' {
                let command = self.parse_command();
                if command == LATEX_NEGATIVE_SPACE {
                    result.truncate(result.trim_end().len());
                    if result.ends_with(LATEX_NAMED_OPERATOR_END) {
                        result.pop();
                    }
                } else {
                    result.push_str(&command);
                }
                continue;
            }
            if character == '^' || character == '_' {
                self.position += 1;
                result.truncate(result.trim_end().len());
                let script = self.parse_scripts(character);
                if result.ends_with(LATEX_NAMED_OPERATOR_END) {
                    result.pop();
                    result.push_str(&script);
                    result.push(LATEX_NAMED_OPERATOR_END);
                } else {
                    result.push_str(&script);
                }
                continue;
            }
            if character.is_whitespace() {
                self.parse_whitespace();
                result.push(' ');
                continue;
            }
            if character == '=' || character == '<' || character == '>' {
                result.truncate(result.trim_end().len());
                result.push(' ');
                result.push(character);
                result.push(' ');
                self.position += 1;
                continue;
            }
            if character == '&' {
                self.position += 1;
                continue;
            }
            if character == '~' {
                self.position += 1;
                result.push(' ');
                continue;
            }
            if character == '.'
                && let Some(index) = latex_trailing_layout_marker(&result)
            {
                let mut appended = false;
                if let Some(LatexLayoutNode::Matrix { lines, .. }) = self.nodes.get_mut(index)
                    && let Some(last) = lines.last_mut()
                {
                    last.push(character);
                    appended = true;
                }
                if appended {
                    self.position += 1;
                    continue;
                }
            }
            result.push(character);
            self.position += 1;
        }
        if end_character.is_some() {
            self.supported = false;
        }
        result
    }

    fn parse_scripts(&mut self, initial_marker: char) -> String {
        let mut sub = None;
        let mut sup = None;
        let mut order = Vec::new();
        let first = self.parse_script();
        if initial_marker == '_' {
            sub = Some(first);
        } else {
            sup = Some(first);
        }
        order.push(initial_marker);
        let mut next_position = self.position;
        while self.at(next_position).is_some_and(char::is_whitespace) {
            next_position += 1;
        }
        let next_marker = self.at(next_position);
        if let Some(marker) = next_marker
            && (marker == '^' || marker == '_')
            && marker != initial_marker
        {
            self.position = next_position + 1;
            let value = self.parse_script();
            if marker == '_' {
                sub = Some(value);
            } else {
                sup = Some(value);
            }
            order.push(marker);
        }
        let sub_unicode = sub
            .as_deref()
            .and_then(|value| latex_unicode_script(value, '_'));
        let sup_unicode = sup
            .as_deref()
            .and_then(|value| latex_unicode_script(value, '^'));
        // A script that is a fraction, a layout of its own, or a multi-character word stays inline so
        // the row stays readable; pi only stacks scripts that a Unicode subscript cannot carry.
        let can_use_layout = [sub.as_deref(), sup.as_deref()]
            .into_iter()
            .flatten()
            .all(|value| !latex_script_needs_layout(value));
        let needs_layout = self.display
            && can_use_layout
            && (self.script_depth > 0
                || (sub.is_some() && sub_unicode.is_none())
                || (sup.is_some() && sup_unicode.is_none()));
        if !needs_layout {
            return order
                .into_iter()
                .map(|kind| {
                    if kind == '_' {
                        sub_unicode.clone().unwrap_or_else(|| {
                            latex_format_script(sub.as_deref().unwrap_or_default(), '_')
                        })
                    } else {
                        sup_unicode.clone().unwrap_or_else(|| {
                            latex_format_script(sup.as_deref().unwrap_or_default(), '^')
                        })
                    }
                })
                .collect();
        }
        let index = self.nodes.len();
        self.nodes.push(LatexLayoutNode::Script {
            lower: sub.as_deref().map(latex_normalize_output),
            upper: sup.as_deref().map(latex_normalize_output),
        });
        latex_layout_marker(index)
    }

    fn parse_script(&mut self) -> String {
        self.script_depth += 1;
        let value = self.parse_required_argument(false);
        self.script_depth -= 1;
        value
    }

    fn parse_whitespace(&mut self) {
        while self.at(self.position).is_some_and(char::is_whitespace) {
            self.position += 1;
        }
    }

    fn parse_command(&mut self) -> String {
        self.position += 1;
        if self.position >= self.source.len() {
            self.supported = false;
            return String::new();
        }
        let first = self.source[self.position];
        if first == '\n' || first == '\r' {
            self.position += 1;
            if first == '\r' && self.at(self.position) == Some('\n') {
                self.position += 1;
            }
            return " ".to_owned();
        }
        let command = if first.is_ascii_alphabetic() {
            let start = self.position;
            while self
                .at(self.position)
                .is_some_and(|character| character.is_ascii_alphabetic())
            {
                self.position += 1;
            }
            self.source[start..self.position].iter().collect::<String>()
        } else {
            self.position += 1;
            first.to_string()
        };
        if command == "\\" {
            return "\n".to_owned();
        }
        if LATEX_SPACING_COMMANDS.contains(&command.as_str()) {
            return " ".to_owned();
        }
        if LATEX_NEGATIVE_SPACING_COMMANDS.contains(&command.as_str()) {
            return LATEX_NEGATIVE_SPACE.to_owned();
        }
        if LATEX_FONT_SWITCH_COMMANDS.contains(&command.as_str()) {
            while self.at(self.position).is_some_and(char::is_whitespace) {
                self.position += 1;
            }
            return String::new();
        }
        if LATEX_IGNORED_COMMANDS.contains(&command.as_str()) {
            return String::new();
        }
        if matches!(command.as_str(), "{" | "}" | "$" | "%" | "#" | "_" | "&") {
            return command;
        }
        if command == "|" {
            return "‖".to_owned();
        }
        if command == "not" {
            let value = self.parse_required_argument(false).trim().to_owned();
            let mut characters = value.chars();
            if let (Some(only), None) = (characters.next(), characters.next())
                && let Some(negated) = latex_negated_symbol(only)
            {
                return format!(" {negated} ");
            }
            let mut characters = value.chars();
            let Some(first) = characters.next() else {
                self.supported = false;
                return String::new();
            };
            let rest = characters.collect::<String>();
            return format!(" {first}\u{338}{rest} ");
        }
        if LATEX_LIMIT_OPERATORS.contains(&command.as_str()) {
            return self.parse_operator(&command, LatexLowerStyle::Bracket, true, true);
        }
        if let Some(symbol) = latex_symbol(&command) {
            if LATEX_DISPLAY_LIMIT_SYMBOLS.contains(&command.as_str()) {
                return self.parse_operator(symbol, LatexLowerStyle::Script, true, false);
            }
            if command == "cdot"
                || command == "times"
                || LATEX_RELATION_COMMANDS.contains(&command.as_str())
            {
                return format!(" {symbol} ");
            }
            return symbol.to_owned();
        }
        if LATEX_NAMED_OPERATORS.contains(&command.as_str()) {
            return format!("{LATEX_NAMED_OPERATOR_START}{command}{LATEX_NAMED_OPERATOR_END}");
        }
        if LATEX_SIZE_COMMANDS.contains(&command.as_str()) {
            return String::new();
        }
        if matches!(command.as_str(), "left" | "middle" | "right") {
            if self.at(self.position) == Some('.') {
                self.position += 1;
            }
            return String::new();
        }
        if matches!(command.as_str(), "frac" | "dfrac" | "tfrac") {
            let should_stack = self.display && self.stack_fractions && command != "tfrac";
            let numerator = self.parse_required_argument(!should_stack);
            let denominator = self.parse_required_argument(!should_stack);
            if should_stack {
                let index = self.nodes.len();
                self.nodes.push(LatexLayoutNode::Fraction {
                    numerator: latex_normalize_output(&numerator),
                    denominator: latex_normalize_output(&denominator),
                });
                return latex_layout_marker(index);
            }
            return latex_format_fraction(&numerator, &denominator);
        }
        if command == "sqrt" {
            let degree = self
                .parse_optional_argument()
                .map(|value| value.trim().to_owned());
            let value = self.parse_required_argument(true);
            return match degree.as_deref() {
                None | Some("2") => latex_format_root(&value, '√'),
                Some("3") => latex_format_root(&value, '∛'),
                Some("4") => latex_format_root(&value, '∜'),
                Some(degree) => format!(
                    "{}{}",
                    latex_format_script(degree, '^'),
                    latex_format_root(&value, '√')
                ),
            };
        }
        if command == "boxed" || command == "fbox" {
            return format!("[{}]", self.parse_required_argument(true).trim());
        }
        if matches!(command.as_str(), "binom" | "dbinom" | "tbinom") {
            let upper = self.parse_required_argument(true);
            let lower = self.parse_required_argument(true);
            return format!("({upper} choose {lower})");
        }
        if let Some(accent) = latex_accent_mark(&command) {
            let value = self.parse_required_argument(true);
            return if value.chars().count() == 1 {
                format!("{value}{accent}")
            } else {
                format!("{command}({value})")
            };
        }
        if command == "mathbb" {
            let value = self.parse_required_argument(true);
            return value
                .chars()
                .map(|character| latex_blackboard(character).unwrap_or(character))
                .collect();
        }
        if command == "operatorname" {
            let starred = self.at(self.position) == Some('*');
            if starred {
                self.position += 1;
            }
            let operator = latex_normalize_output(&self.parse_required_argument(true))
                .trim()
                .to_owned();
            return self.parse_operator(&operator, LatexLowerStyle::Bracket, starred, true);
        }
        if command == "mod" || command == "bmod" {
            return " mod ".to_owned();
        }
        if command == "pmod" || command == "pod" {
            let value = self.parse_required_argument(true).trim().to_owned();
            return if command == "pmod" {
                format!(" (mod {value})")
            } else {
                format!(" ({value})")
            };
        }
        if command == "overset" || command == "stackrel" {
            let upper = self.parse_required_argument(true);
            let value = self.parse_required_argument(true).trim().to_owned();
            return format!("{value}{}", latex_format_script(&upper, '^'));
        }
        if command == "underset" {
            let lower = self.parse_required_argument(true);
            let value = self.parse_required_argument(true).trim().to_owned();
            return format!("{value}{}", latex_format_script(&lower, '_'));
        }
        if LATEX_PLAIN_WRAPPERS.contains(&command.as_str()) {
            let value = self.parse_required_argument(true);
            // `\text` and `\mbox` keep their spacing; the font wrappers only carry their content.
            return if command.starts_with("text") || command == "mbox" {
                value
            } else {
                value.trim().to_owned()
            };
        }
        if command == "begin" {
            return self.parse_environment();
        }
        if command == "end" {
            self.supported = false;
            return String::new();
        }
        self.supported = false;
        format!("\\{command}")
    }

    fn parse_operator(
        &mut self,
        operator: &str,
        inline_lower_style: LatexLowerStyle,
        display_limits: bool,
        spaced: bool,
    ) -> String {
        let mut use_display_limits = display_limits;
        let mut modifier_position = self.position;
        while self
            .at(modifier_position)
            .is_some_and(|character| character == ' ' || character == '\t')
        {
            modifier_position += 1;
        }
        if let Some(modifier) = self.parse_limits_modifier(modifier_position) {
            use_display_limits = modifier.0;
            self.position = modifier.1;
        }
        let mut lower = None;
        let mut upper = None;
        loop {
            let mut script_position = self.position;
            while self
                .at(script_position)
                .is_some_and(|character| character == ' ' || character == '\t')
            {
                script_position += 1;
            }
            match self.at(script_position) {
                Some('_') | Some('^') => {}
                _ => break,
            }
            let kind = self.source[script_position];
            self.position = script_position + 1;
            let value =
                latex_normalize_output(&self.parse_required_argument(false)).replace(' ', "");
            if kind == '_' {
                if lower.is_some() {
                    self.supported = false;
                }
                lower = Some(value);
            } else {
                if upper.is_some() {
                    self.supported = false;
                }
                upper = Some(value);
            }
        }
        if self.display && use_display_limits && (lower.is_some() || upper.is_some()) {
            let index = self.nodes.len();
            self.nodes.push(LatexLayoutNode::Operator {
                operator: operator.to_owned(),
                lower,
                upper,
            });
            return latex_layout_marker(index);
        }
        let mut rendered = operator.to_owned();
        if let Some(lower) = &lower {
            rendered.push_str(&match inline_lower_style {
                LatexLowerStyle::Bracket => format!("[{lower}]"),
                LatexLowerStyle::Script => latex_format_script(lower, '_'),
            });
        }
        if let Some(upper) = &upper {
            rendered.push_str(&latex_format_script(upper, '^'));
        }
        if spaced {
            format!(" {rendered} ")
        } else {
            rendered
        }
    }

    /// The `\limits` or `\nolimits` modifier at `position`, and the position after it.
    fn parse_limits_modifier(&self, position: usize) -> Option<(bool, usize)> {
        for (name, display) in [("limits", true), ("nolimits", false)] {
            let rest = self.remaining_from(position);
            let Some(after) = rest.strip_prefix('\\')?.strip_prefix(name) else {
                continue;
            };
            if !after.starts_with(|character: char| character.is_ascii_alphabetic()) {
                return Some((display, position + 1 + name.len()));
            }
        }
        None
    }

    fn remaining_from(&self, position: usize) -> String {
        self.source[position.min(self.source.len())..]
            .iter()
            .collect()
    }

    fn parse_required_argument(&mut self, stack_fractions: bool) -> String {
        let previous = self.stack_fractions;
        self.stack_fractions = previous && stack_fractions;
        let value = self.parse_required_argument_value();
        self.stack_fractions = previous;
        value
    }

    fn parse_required_argument_value(&mut self) -> String {
        while self.at(self.position).is_some_and(char::is_whitespace) {
            self.position += 1;
        }
        let Some(character) = self.at(self.position) else {
            self.supported = false;
            return String::new();
        };
        if character == '{' {
            self.position += 1;
            return self.parse_sequence(Some('}'));
        }
        if character == '\\' {
            return self.parse_command();
        }
        self.position += 1;
        character.to_string()
    }

    fn parse_optional_argument(&mut self) -> Option<String> {
        while self
            .at(self.position)
            .is_some_and(|character| character == ' ' || character == '\t')
        {
            self.position += 1;
        }
        if self.at(self.position) != Some('[') {
            return None;
        }
        let end = (self.position + 1..self.source.len()).find(|index| self.source[*index] == ']');
        let Some(end) = end else {
            self.supported = false;
            return None;
        };
        let value = self.source[self.position + 1..end]
            .iter()
            .collect::<String>();
        self.position = end + 1;
        Some(self.render_nested(&value, true))
    }

    fn read_raw_group(&mut self) -> Option<String> {
        while self
            .at(self.position)
            .is_some_and(|character| character == ' ' || character == '\t')
        {
            self.position += 1;
        }
        if self.at(self.position) != Some('{') {
            self.supported = false;
            return None;
        }
        self.position += 1;
        let start = self.position;
        let mut depth = 1;
        while self.position < self.source.len() {
            let character = self.source[self.position];
            if character == '\\' {
                self.position += 2;
                continue;
            }
            if character == '{' {
                depth += 1;
            }
            if character == '}' {
                depth -= 1;
            }
            if depth == 0 {
                let value = self.source[start..self.position].iter().collect::<String>();
                self.position += 1;
                return Some(value);
            }
            self.position += 1;
        }
        self.supported = false;
        None
    }

    fn render_nested(&mut self, source: &str, stack_fractions: bool) -> String {
        let display = self.display && stack_fractions;
        let characters = source.chars().collect::<Vec<_>>();
        let mut nested = LatexParser::new(&characters, &mut *self.nodes, display);
        match nested.render() {
            Some(rendered) => rendered,
            None => {
                self.supported = false;
                source.to_owned()
            }
        }
    }

    fn parse_environment(&mut self) -> String {
        let Some(environment) = self.read_raw_group() else {
            return String::new();
        };
        let end_marker = format!("\\end{{{environment}}}");
        let marker = end_marker.chars().collect::<Vec<_>>();
        let end = (self.position..self.source.len())
            .find(|start| self.source[*start..].starts_with(&marker));
        let Some(end) = end else {
            self.supported = false;
            return String::new();
        };
        let body = self.source[self.position..end].iter().collect::<String>();
        self.position = end + marker.len();
        if matches!(
            environment.as_str(),
            "equation" | "equation*" | "displaymath"
        ) {
            return self.render_nested(&body, true).trim().to_owned();
        }
        if matches!(
            environment.as_str(),
            "aligned"
                | "align"
                | "align*"
                | "alignedat"
                | "alignat"
                | "alignat*"
                | "gather"
                | "gathered"
                | "multline"
                | "multline*"
                | "split"
        ) {
            let aligned_at = matches!(environment.as_str(), "alignedat" | "alignat" | "alignat*");
            let aligned_body = if aligned_at {
                latex_strip_leading_group(&body)
            } else {
                body
            };
            let rows = latex_split_environment_rows(&aligned_body)
                .iter()
                .map(|row| {
                    let cells = row.split('&').collect::<Vec<_>>();
                    let source = if aligned_at {
                        let mut parts = Vec::new();
                        let mut index = 0;
                        while index < cells.len() {
                            let end = (index + 2).min(cells.len());
                            parts.push(cells[index..end].join(""));
                            index += 2;
                        }
                        parts.join(" ")
                    } else {
                        cells.join("")
                    };
                    self.render_nested(&source, true).trim().to_owned()
                })
                .filter(|row| !row.is_empty())
                .collect::<Vec<_>>();
            return rows.join("\n");
        }
        if matches!(environment.as_str(), "cases" | "cases*") {
            return self.parse_cases(&body);
        }
        if matches!(
            environment.as_str(),
            "array"
                | "matrix"
                | "smallmatrix"
                | "pmatrix"
                | "bmatrix"
                | "Bmatrix"
                | "vmatrix"
                | "Vmatrix"
        ) {
            let matrix_body = if environment == "array" {
                latex_strip_leading_group(&body)
            } else {
                body
            };
            return self.parse_matrix(&environment, &matrix_body);
        }
        self.supported = false;
        body
    }

    fn parse_cases(&mut self, body: &str) -> String {
        let rows = latex_split_environment_rows(body)
            .iter()
            .map(|row| {
                row.split('&')
                    .map(|cell| self.render_nested(cell, false).trim().to_owned())
                    .collect::<Vec<_>>()
            })
            .filter(|row| row.iter().any(|cell| !cell.is_empty()))
            .collect::<Vec<_>>();
        let values = rows
            .iter()
            .map(|row| latex_strip_trailing_comma(row.first().map_or("", String::as_str)))
            .collect::<Vec<_>>();
        let value_width = values
            .iter()
            .map(|value| display_width(value))
            .max()
            .unwrap_or(0);
        let contents = rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let value = &values[index];
                let condition = row.get(1).map_or("", String::as_str);
                if condition.is_empty() {
                    return value.clone();
                }
                let prefix = if latex_cases_condition_prefix(condition) {
                    " "
                } else {
                    " if "
                };
                format!(
                    "{value}{}{prefix}{condition}",
                    LATEX_PROTECTED_SPACE
                        .to_string()
                        .repeat(value_width.saturating_sub(display_width(value)))
                )
            })
            .collect::<Vec<_>>();
        if contents.len() <= 1 {
            return contents
                .first()
                .map_or_else(String::new, |content| format!("⎧ {content}"));
        }
        let middle = contents.len() / 2;
        let mut visual_rows = contents
            .iter()
            .map(|content| Some(content.clone()))
            .collect::<Vec<_>>();
        if contents.len() % 2 == 0 {
            visual_rows.insert(middle, None);
        }
        let count = visual_rows.len();
        let lines = visual_rows
            .into_iter()
            .enumerate()
            .map(|(index, content)| {
                let delimiter = if index == 0 {
                    "⎧"
                } else if index + 1 == count {
                    "⎩"
                } else {
                    "⎨"
                };
                match content {
                    Some(content) => format!("{delimiter} {content}"),
                    None => delimiter.to_owned(),
                }
            })
            .collect::<Vec<_>>();
        let index = self.nodes.len();
        self.nodes.push(LatexLayoutNode::Matrix {
            lines,
            baseline: middle,
        });
        latex_layout_marker(index)
    }

    fn parse_matrix(&mut self, environment: &str, body: &str) -> String {
        let matrix = latex_split_environment_rows(body)
            .iter()
            .map(|row| {
                row.split('&')
                    .map(|cell| self.render_nested(cell, false).trim().to_owned())
                    .collect::<Vec<_>>()
            })
            .filter(|row| row.iter().any(|cell| !cell.is_empty()))
            .collect::<Vec<_>>();
        let column_count = matrix.iter().map(Vec::len).max().unwrap_or(0);
        let column_widths = (0..column_count)
            .map(|column| {
                matrix
                    .iter()
                    .map(|row| display_width(row.get(column).map_or("", String::as_str)))
                    .max()
                    .unwrap_or(0)
            })
            .collect::<Vec<_>>();
        let rows = matrix
            .iter()
            .map(|row| {
                (0..column_count)
                    .map(|column| {
                        let cell = row.get(column).map_or("", String::as_str);
                        format!(
                            "{cell}{}",
                            LATEX_PROTECTED_SPACE
                                .to_string()
                                .repeat(column_widths[column].saturating_sub(display_width(cell)))
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(" │ ")
            })
            .collect::<Vec<_>>();
        let lines = if matches!(environment, "array" | "matrix" | "smallmatrix") {
            rows
        } else {
            let Some(delimiters) = latex_matrix_delimiters(environment) else {
                self.supported = false;
                return rows.join("\n");
            };
            rows.iter()
                .enumerate()
                .map(|(index, row)| {
                    let count = rows.len();
                    let (left, right) = if index == 0 {
                        (delimiters[0], delimiters[1])
                    } else if index + 1 == count {
                        (delimiters[4], delimiters[5])
                    } else {
                        (delimiters[2], delimiters[3])
                    };
                    format!("{left} {row} {right}")
                })
                .collect::<Vec<_>>()
        };
        if lines.len() <= 1 {
            return lines.first().cloned().unwrap_or_default();
        }
        let index = self.nodes.len();
        self.nodes
            .push(LatexLayoutNode::Matrix { lines, baseline: 0 });
        latex_layout_marker(index)
    }
}

/// The delimiters a matrix environment wraps its rows in.
fn latex_matrix_delimiters(environment: &str) -> Option<[&'static str; 6]> {
    Some(match environment {
        "pmatrix" => ["⎛", "⎞", "⎜", "⎟", "⎝", "⎠"],
        "bmatrix" => ["⎡", "⎤", "⎢", "⎥", "⎣", "⎦"],
        "Bmatrix" => ["⎧", "⎫", "⎨", "⎬", "⎩", "⎭"],
        "vmatrix" => ["│", "│", "│", "│", "│", "│"],
        "Vmatrix" => ["║", "║", "║", "║", "║", "║"],
        _ => return None,
    })
}

fn latex_layout_marker(index: usize) -> String {
    format!("{LATEX_LAYOUT_MARKER_START}{index}{LATEX_LAYOUT_MARKER_END}")
}

/// The index of the layout node a rendered value ends with, if it ends with a marker.
fn latex_trailing_layout_marker(value: &str) -> Option<usize> {
    let rest = value.strip_suffix(LATEX_LAYOUT_MARKER_END)?;
    let start = rest.rfind(LATEX_LAYOUT_MARKER_START)?;
    rest[start + LATEX_LAYOUT_MARKER_START.len_utf8()..]
        .parse()
        .ok()
}

/// The layout markers in one rendered row, with the byte range each marker spans.
fn latex_layout_markers(line: &str) -> Vec<(usize, usize, usize)> {
    let mut markers = Vec::new();
    let mut cursor = 0;
    while let Some(offset) = line[cursor..].find(LATEX_LAYOUT_MARKER_START) {
        let start = cursor + offset;
        let digits_start = start + LATEX_LAYOUT_MARKER_START.len_utf8();
        let Some(end_offset) = line[digits_start..].find(LATEX_LAYOUT_MARKER_END) else {
            break;
        };
        let digits_end = digits_start + end_offset;
        let end = digits_end + LATEX_LAYOUT_MARKER_END.len_utf8();
        if let Ok(index) = line[digits_start..digits_end].parse::<usize>() {
            markers.push((start, end, index));
        }
        cursor = end;
    }
    markers
}

/// Stacks the layout nodes a rendered formula refers to into rows.
fn latex_render_layout(source: &str, nodes: &[LatexLayoutNode]) -> LatexLayout {
    let mut rendered_lines = Vec::new();
    let mut first_baseline = 0;
    for (line_index, source_line) in source.split('\n').enumerate() {
        let mut layouts = Vec::new();
        let mut position = 0;
        let mut previous: Option<&LatexLayoutNode> = None;
        for (start, end, index) in latex_layout_markers(source_line) {
            let Some(node) = nodes.get(index) else {
                continue;
            };
            if start > position {
                let sliced = &source_line[position..start];
                let trimmed = if previous.is_some() {
                    sliced.trim_start()
                } else {
                    sliced
                }
                .trim_end();
                let preserve_leading_space =
                    matches!(previous, Some(LatexLayoutNode::Matrix { .. }))
                        && sliced.starts_with(char::is_whitespace);
                let preserve_trailing_space = matches!(node, LatexLayoutNode::Matrix { .. })
                    && sliced.ends_with(char::is_whitespace);
                let text = if !trimmed.is_empty() {
                    format!(
                        "{}{trimmed}{}",
                        if preserve_leading_space { " " } else { "" },
                        if preserve_trailing_space { " " } else { "" }
                    )
                } else if preserve_leading_space || preserve_trailing_space {
                    " ".to_owned()
                } else {
                    String::new()
                };
                layouts.push(LatexLayout {
                    width: display_width(&text),
                    lines: vec![text],
                    baseline: 0,
                });
            }
            layouts.push(latex_node_layout(node, nodes));
            position = end;
            previous = Some(node);
        }
        if position < source_line.len() {
            let sliced = &source_line[position..];
            let trimmed = if previous.is_some() {
                sliced.trim_start()
            } else {
                sliced
            };
            let text = if matches!(previous, Some(LatexLayoutNode::Matrix { .. }))
                && sliced.starts_with(char::is_whitespace)
            {
                format!(" {trimmed}")
            } else {
                trimmed.to_owned()
            };
            layouts.push(LatexLayout {
                width: display_width(&text),
                lines: vec![text],
                baseline: 0,
            });
        }
        let line_layout = latex_join_layouts(&layouts);
        if line_index == 0 {
            first_baseline = line_layout.baseline;
        }
        rendered_lines.extend(line_layout.lines);
    }
    LatexLayout {
        width: rendered_lines
            .iter()
            .map(|line| display_width(line))
            .max()
            .unwrap_or(0),
        lines: rendered_lines,
        baseline: first_baseline,
    }
}

fn latex_node_layout(node: &LatexLayoutNode, nodes: &[LatexLayoutNode]) -> LatexLayout {
    match node {
        LatexLayoutNode::Fraction {
            numerator,
            denominator,
        } => {
            let numerator = latex_render_layout(numerator, nodes);
            let denominator = latex_render_layout(denominator, nodes);
            let content_width = numerator.width.max(denominator.width).max(1);
            let width = content_width + 2;
            let mut lines = numerator
                .lines
                .iter()
                .map(|line| latex_pad_layout_line(line, width, true))
                .collect::<Vec<_>>();
            lines.push(format!(" {} ", "─".repeat(content_width)));
            lines.extend(
                denominator
                    .lines
                    .iter()
                    .map(|line| latex_pad_layout_line(line, width, true)),
            );
            LatexLayout {
                lines,
                width,
                baseline: numerator.lines.len(),
            }
        }
        LatexLayoutNode::Operator {
            operator,
            lower,
            upper,
        } => {
            let content_width = display_width(operator)
                .max(lower.as_deref().map_or(0, display_width))
                .max(upper.as_deref().map_or(0, display_width));
            let mut lines = Vec::new();
            if let Some(upper) = upper {
                lines.push(format!(
                    "{} ",
                    latex_pad_layout_line(upper, content_width, true)
                ));
            }
            lines.push(format!(
                "{} ",
                latex_pad_layout_line(operator, content_width, true)
            ));
            if let Some(lower) = lower {
                lines.push(format!(
                    "{} ",
                    latex_pad_layout_line(lower, content_width, true)
                ));
            }
            LatexLayout {
                lines,
                width: content_width + 1,
                baseline: usize::from(upper.is_some()),
            }
        }
        LatexLayoutNode::Script { lower, upper } => {
            let upper = upper
                .as_deref()
                .map(|upper| latex_render_layout(upper, nodes));
            let lower = lower
                .as_deref()
                .map(|lower| latex_render_layout(lower, nodes));
            let width = upper
                .as_ref()
                .map_or(0, |upper| upper.width)
                .max(lower.as_ref().map_or(0, |lower| lower.width));
            let mut lines = Vec::new();
            if let Some(upper) = &upper {
                lines.extend(
                    upper
                        .lines
                        .iter()
                        .map(|line| latex_pad_layout_line(line, width, false)),
                );
            }
            lines.push(" ".repeat(width));
            if let Some(lower) = &lower {
                lines.extend(
                    lower
                        .lines
                        .iter()
                        .map(|line| latex_pad_layout_line(line, width, false)),
                );
            }
            LatexLayout {
                lines,
                width,
                baseline: upper.as_ref().map_or(0, |upper| upper.lines.len()),
            }
        }
        LatexLayoutNode::Matrix { lines, baseline } => {
            let width = lines
                .iter()
                .map(|line| display_width(line))
                .max()
                .unwrap_or(0);
            LatexLayout {
                lines: lines
                    .iter()
                    .map(|line| latex_pad_layout_line(line, width, false))
                    .collect(),
                width,
                baseline: *baseline,
            }
        }
    }
}

fn latex_pad_layout_line(line: &str, width: usize, centered: bool) -> String {
    let padding = width.saturating_sub(display_width(line));
    let left = if centered { padding / 2 } else { 0 };
    format!("{}{line}{}", " ".repeat(left), " ".repeat(padding - left))
}

/// Places layouts side by side on the shared baseline, which is how a row of nodes becomes rows.
fn latex_join_layouts(layouts: &[LatexLayout]) -> LatexLayout {
    if layouts.is_empty() {
        return LatexLayout {
            lines: vec![String::new()],
            width: 0,
            baseline: 0,
        };
    }
    let baseline = layouts
        .iter()
        .map(|layout| layout.baseline)
        .max()
        .unwrap_or(0);
    let below = layouts
        .iter()
        .map(|layout| layout.lines.len().saturating_sub(layout.baseline + 1))
        .max()
        .unwrap_or(0);
    let mut lines = Vec::new();
    for row in 0..=baseline + below {
        let mut line = String::new();
        for layout in layouts {
            let source_row = row as isize - baseline as isize + layout.baseline as isize;
            if source_row >= 0 && (source_row as usize) < layout.lines.len() {
                let source_line = &layout.lines[source_row as usize];
                line.push_str(&latex_pad_layout_line(source_line, layout.width, false));
            } else {
                line.push_str(&" ".repeat(layout.width));
            }
        }
        lines.push(line.trim_end().to_owned());
    }
    LatexLayout {
        lines,
        width: layouts.iter().map(|layout| layout.width).sum(),
        baseline,
    }
}

fn latex_normalize_script_value(value: &str) -> String {
    let mut output = String::new();
    let mut characters = value.trim().chars().peekable();
    while let Some(character) = characters.next() {
        if matches!(character, '=' | '+' | '-') {
            output.truncate(output.trim_end().len());
            output.push(character);
            while characters.peek().is_some_and(|next| next.is_whitespace()) {
                characters.next();
            }
        } else {
            output.push(character);
        }
    }
    output
}

/// The Unicode form of a script, when every character of it sits on the same baseline.
fn latex_unicode_script(value: &str, kind: char) -> Option<String> {
    latex_normalize_script_value(value)
        .chars()
        .map(|character| {
            if kind == '_' {
                latex_subscript(character)
            } else {
                latex_superscript(character)
            }
        })
        .collect()
}

fn latex_format_script(value: &str, kind: char) -> String {
    let value = latex_normalize_script_value(value);
    if let Some(unicode) = latex_unicode_script(&value, kind) {
        return unicode;
    }
    let prefix = if kind == '_' { "_" } else { "^" };
    let single_character = value.chars().count() == 1;
    let short_word = kind == '_'
        && !value.is_empty()
        && value
            .chars()
            .all(|character| character.is_ascii_alphabetic());
    if single_character || short_word {
        format!("{prefix}{value}")
    } else {
        format!("{prefix}({value})")
    }
}

/// Whether a script cannot be stacked because it already carries a layout or reads as a word.
fn latex_script_needs_layout(value: &str) -> bool {
    value.contains('/')
        || (!value.contains(LATEX_LAYOUT_MARKER_START)
            && value.chars().count() > 1
            && !value.chars().any(|character| {
                character.is_ascii_uppercase() || character == '*' || character == '∗'
            }))
}

fn latex_format_fraction(numerator: &str, denominator: &str) -> String {
    let numerator = numerator.trim();
    let denominator = denominator.trim();
    let simple_numerator = !numerator.is_empty()
        && numerator
            .chars()
            .all(|character| character.is_alphanumeric() || character == '.');
    let simple_denominator = (!denominator.is_empty()
        && denominator
            .chars()
            .all(|character| character.is_numeric() || character == '.'))
        || denominator.chars().count() == 1;
    let numerator = if simple_numerator {
        numerator.to_owned()
    } else {
        format!("({numerator})")
    };
    let denominator = if simple_denominator {
        denominator.to_owned()
    } else {
        format!("({denominator})")
    };
    format!("{numerator}/{denominator}")
}

fn latex_format_root(value: &str, symbol: char) -> String {
    let value = value.trim();
    let simple = !value.is_empty()
        && value
            .chars()
            .all(|character| character.is_alphanumeric() || character == '.');
    if simple {
        format!("{symbol}{value}")
    } else {
        format!("{symbol}({value})")
    }
}

/// Collapses a rendered expression to the spacing and rows pi paints.
fn latex_normalize_output(value: &str) -> String {
    let characters = value.chars().collect::<Vec<_>>();
    let mut output = String::with_capacity(value.len());
    for (index, character) in characters.iter().copied().enumerate() {
        if character == LATEX_NAMED_OPERATOR_START {
            let previous = output.chars().next_back();
            if previous.is_some_and(|previous| {
                previous.is_alphanumeric()
                    || matches!(previous, ')' | '}' | LATEX_LAYOUT_MARKER_END)
            }) {
                output.push(' ');
            }
            continue;
        }
        if character == LATEX_NAMED_OPERATOR_END {
            let next = characters.get(index + 1).copied();
            if next.is_some_and(|next| {
                next.is_alphanumeric() || next == '√' || next == LATEX_LAYOUT_MARKER_START
            }) {
                output.push(' ');
            }
            continue;
        }
        output.push(character);
    }
    let lines = output
        .split('\n')
        .map(|line| {
            let mut collapsed = String::with_capacity(line.len());
            let mut in_run = false;
            for character in line.chars() {
                if character == ' ' || character == '\t' {
                    if !in_run {
                        collapsed.push(' ');
                    }
                    in_run = true;
                } else {
                    collapsed.push(character);
                    in_run = false;
                }
            }
            collapsed.trim().to_owned()
        })
        .collect::<Vec<_>>();
    let count = lines.len();
    lines
        .iter()
        .enumerate()
        .filter(|(index, line)| !line.is_empty() || (*index > 0 && index + 1 < count))
        .map(|(_, line)| line.as_str())
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

fn latex_strip_leading_group(body: &str) -> String {
    let trimmed = body.trim_start();
    if let Some(rest) = trimmed.strip_prefix('{')
        && let Some(end) = rest.find('}')
    {
        return rest[end + 1..].to_owned();
    }
    body.to_owned()
}

fn latex_strip_trailing_comma(value: &str) -> String {
    match value.trim_end().strip_suffix(',') {
        Some(rest) => rest.to_owned(),
        None => value.to_owned(),
    }
}

fn latex_cases_condition_prefix(condition: &str) -> bool {
    let lowercase = condition.to_lowercase();
    ["if", "when", "for", "otherwise"].iter().any(|prefix| {
        lowercase.starts_with(prefix)
            && !lowercase[prefix.len()..]
                .chars()
                .next()
                .is_some_and(|character| character.is_alphanumeric() || character == '_')
    })
}

/// Splits an environment body at the `\\` row separators, dropping an optional `[..]` spacing.
fn latex_split_environment_rows(body: &str) -> Vec<String> {
    let characters = body.chars().collect::<Vec<_>>();
    let mut rows = Vec::new();
    let mut current = String::new();
    let mut index = 0;
    while index < characters.len() {
        if characters[index] == '\\' && characters.get(index + 1) == Some(&'\\') {
            let mut end = index + 2;
            if characters.get(end) == Some(&'[') {
                let mut cursor = end + 1;
                let mut close = None;
                while cursor < characters.len() {
                    let character = characters[cursor];
                    if character == ']' {
                        close = Some(cursor);
                        break;
                    }
                    if character == '\n' {
                        break;
                    }
                    cursor += 1;
                }
                if let Some(close) = close {
                    end = close + 1;
                }
            }
            rows.push(std::mem::take(&mut current));
            index = end;
            continue;
        }
        current.push(characters[index]);
        index += 1;
    }
    rows.push(current);
    rows
}

/// Whether display math would swallow a table that starts inside it.
fn latex_contains_table_start(source: &str) -> bool {
    let lines = source.split('\n').collect::<Vec<_>>();
    for index in 0..lines.len().saturating_sub(1) {
        let delimiter_row = lines[index + 1];
        if (delimiter_row.contains('|') || lines[index].contains('|'))
            && is_latex_table_delimiter_row(delimiter_row)
        {
            return true;
        }
    }
    false
}

fn is_latex_table_delimiter_row(line: &str) -> bool {
    let indentation = line.bytes().take_while(|byte| *byte == b' ').count();
    if indentation > 3 {
        return false;
    }
    let bytes = line.as_bytes();
    let mut index = indentation;
    if bytes.get(index) == Some(&b'|') {
        index += 1;
    }
    loop {
        while matches!(bytes.get(index), Some(&b' ' | &b'\t')) {
            index += 1;
        }
        if bytes.get(index) == Some(&b':') {
            index += 1;
        }
        let dashes = index;
        while bytes.get(index) == Some(&b'-') {
            index += 1;
        }
        if index == dashes {
            return false;
        }
        if bytes.get(index) == Some(&b':') {
            index += 1;
        }
        while matches!(bytes.get(index), Some(&b' ' | &b'\t')) {
            index += 1;
        }
        match bytes.get(index) {
            None => return true,
            Some(b'|') => {
                index += 1;
                if bytes[index..]
                    .iter()
                    .all(|byte| *byte == b' ' || *byte == b'\t')
                {
                    return true;
                }
            }
            Some(_) => return false,
        }
    }
}

/// The TeX commands pi treats as math when a dollar sign is still open at the end of a segment.
fn latex_looks_like_pending_math(value: &str) -> bool {
    let mut characters = value.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\\'
            && characters
                .peek()
                .is_some_and(|next| next.is_ascii_alphabetic())
        {
            return true;
        }
        if matches!(
            character,
            '_' | '^'
                | '='
                | '+'
                | '*'
                | '/'
                | '<'
                | '>'
                | '('
                | ')'
                | '['
                | ']'
                | '|'
                | '±'
                | '≤'
                | '≥'
                | '≠'
                | '≈'
                | '∈'
                | '→'
                | '⇒'
                | '∞'
                | '∫'
                | '∑'
                | '√'
                | '-'
        ) {
            return true;
        }
    }
    false
}

/// pi keeps `$NAME$word` as text so shell variables and identifiers are not read as math.
fn latex_is_upper_identifier(value: &str) -> bool {
    let characters = value.chars().collect::<Vec<_>>();
    let Some(first) = characters.first() else {
        return false;
    };
    if !(first.is_ascii_uppercase() || *first == '_') {
        return false;
    }
    let mut index = 1;
    while index < characters.len()
        && (characters[index].is_ascii_uppercase()
            || characters[index].is_ascii_digit()
            || characters[index] == '_')
    {
        index += 1;
    }
    if index == characters.len() {
        return true;
    }
    index + 1 == characters.len()
        && !(characters[index].is_ascii_alphanumeric()
            || characters[index] == '_'
            || characters[index].is_ascii_whitespace())
}

fn latex_starts_identifier(value: &str) -> bool {
    value
        .chars()
        .next()
        .is_some_and(|character| character.is_ascii_alphabetic() || character == '_')
}

fn latex_is_escaped(text: &str, index: usize) -> bool {
    let mut backslashes = 0;
    for character in text[..index].chars().rev() {
        if character != '\\' {
            break;
        }
        backslashes += 1;
    }
    backslashes % 2 == 1
}

/// One inline LaTeX token pi's tokenizer recognizes.
enum LatexSpan<'a> {
    /// A closed formula, rendered unless the renderer rejects it.
    Formula { end: usize, source: &'a str },
    /// A formula still open at the end of the segment, which pi passes through unchanged.
    Literal { end: usize },
}

/// The inline LaTeX token at `start`, following pi's delimiters and its dollar-sign guards.
fn parse_latex_span(text: &str, start: usize) -> Option<LatexSpan<'_>> {
    let rest = &text[start..];
    let (opening, closing) = if rest.starts_with("$$") {
        ("$$", "$$")
    } else if rest.starts_with("\\(") {
        ("\\(", "\\)")
    } else if rest.starts_with("\\[") {
        ("\\[", "\\]")
    } else if rest.starts_with('$')
        && rest[1..]
            .chars()
            .next()
            .is_some_and(|character| !character.is_whitespace())
    {
        ("$", "$")
    } else {
        return None;
    };
    let content_start = start + opening.len();
    let mut search = content_start;
    let mut closing_start = None;
    while let Some(offset) = text[search..].find(closing) {
        let position = search + offset;
        if !latex_is_escaped(text, position) {
            closing_start = Some(position);
            break;
        }
        search = position + closing.len();
    }
    let Some(closing_start) = closing_start else {
        if opening.starts_with('\\') || latex_looks_like_pending_math(&text[content_start..]) {
            return Some(LatexSpan::Literal { end: text.len() });
        }
        return None;
    };
    let content = &text[content_start..closing_start];
    if content.is_empty() || content.contains('\n') {
        return None;
    }
    let end = closing_start + closing.len();
    if opening == "$" {
        let after = &text[end..];
        if content.ends_with(char::is_whitespace)
            || after.starts_with(|character: char| character.is_ascii_digit())
            || (latex_is_upper_identifier(content) && latex_starts_identifier(after))
            || content.contains('`')
        {
            return None;
        }
    }
    Some(LatexSpan::Formula {
        end,
        source: content,
    })
}

/// A block-level LaTeX token pi's block tokenizer recognizes at the start of a segment.
struct LatexBlock {
    /// The source lines the token consumes.
    lines: usize,
    /// The TeX between the delimiters.
    source: String,
    /// The raw block pi falls back to when the renderer rejects it or it does not fit.
    raw: String,
    /// Whether the block is still open, which pi passes through unchanged.
    pending: bool,
}

/// The display math block starting at `tail`, following pi's block tokenizer.
fn parse_latex_block(tail: &str) -> Option<LatexBlock> {
    if let Some(block) = latex_delimited_block(tail, "$$", "$$") {
        return Some(block);
    }
    if let Some(block) = latex_delimited_block(tail, "\\[", "\\]") {
        return Some(block);
    }
    if let Some(block) = latex_pending_block(tail, "\\[", false) {
        return Some(block);
    }
    latex_pending_block(tail, "$$", true)
}

fn latex_block_indent(tail: &str) -> Option<&str> {
    let indentation = tail.bytes().take_while(|byte| *byte == b' ').count();
    (indentation <= 3).then(|| &tail[indentation..])
}

fn latex_delimited_block(tail: &str, opening: &str, closing: &str) -> Option<LatexBlock> {
    let content_start = tail.len() - latex_block_indent(tail)?.strip_prefix(opening)?.len();
    let rest = &tail[content_start..];
    let rest = rest.trim_start_matches([' ', '\t']);
    let rest = rest.strip_prefix('\n').unwrap_or(rest);
    let mut search = 0;
    let mut closing_at = None;
    while let Some(offset) = rest[search..].find(closing) {
        let position = search + offset;
        let after = rest[position + closing.len()..].trim_start_matches([' ', '\t']);
        if after.is_empty() || after.starts_with('\n') {
            closing_at = Some(position);
            break;
        }
        search = position + closing.len();
    }
    let closing_at = closing_at?;
    let content = &rest[..closing_at];
    if content.is_empty() || latex_contains_table_start(content) {
        return None;
    }
    let mut raw_end = tail.len() - rest.len() + closing_at + closing.len();
    let after = &tail[raw_end..];
    raw_end += after.len() - after.trim_start_matches([' ', '\t']).len();
    if tail[raw_end..].starts_with('\n') {
        raw_end += 1;
    }
    let raw = &tail[..raw_end];
    Some(LatexBlock {
        lines: latex_block_lines(raw),
        source: content.to_owned(),
        raw: raw.to_owned(),
        pending: false,
    })
}

fn latex_pending_block(tail: &str, opening: &str, needs_math: bool) -> Option<LatexBlock> {
    let rest = latex_block_indent(tail)?.strip_prefix(opening)?;
    let rest = rest.trim_start_matches([' ', '\t']);
    let rest = rest.strip_prefix('\n').unwrap_or(rest);
    if rest.is_empty()
        || latex_contains_table_start(rest)
        || (needs_math && !latex_looks_like_pending_math(rest))
    {
        return None;
    }
    Some(LatexBlock {
        lines: latex_block_lines(tail),
        source: rest.to_owned(),
        raw: tail.to_owned(),
        pending: true,
    })
}

/// The number of source lines a raw block token covers.
fn latex_block_lines(raw: &str) -> usize {
    let newlines = raw.matches('\n').count();
    if raw.ends_with('\n') {
        newlines
    } else {
        newlines + 1
    }
}

/// The TeX command symbols pi's LaTeX renderer maps to Unicode.
fn latex_symbol(command: &str) -> Option<&'static str> {
    Some(match command {
        "alpha" => "\u{3b1}",
        "beta" => "\u{3b2}",
        "gamma" => "\u{3b3}",
        "delta" => "\u{3b4}",
        "epsilon" => "\u{3f5}",
        "varepsilon" => "\u{3b5}",
        "zeta" => "\u{3b6}",
        "eta" => "\u{3b7}",
        "theta" => "\u{3b8}",
        "vartheta" => "\u{3d1}",
        "iota" => "\u{3b9}",
        "kappa" => "\u{3ba}",
        "varkappa" => "\u{3f0}",
        "lambda" => "\u{3bb}",
        "mu" => "\u{3bc}",
        "nu" => "\u{3bd}",
        "xi" => "\u{3be}",
        "pi" => "\u{3c0}",
        "varpi" => "\u{3d6}",
        "rho" => "\u{3c1}",
        "varrho" => "\u{3f1}",
        "sigma" => "\u{3c3}",
        "varsigma" => "\u{3c2}",
        "tau" => "\u{3c4}",
        "upsilon" => "\u{3c5}",
        "phi" => "\u{3d5}",
        "varphi" => "\u{3c6}",
        "chi" => "\u{3c7}",
        "psi" => "\u{3c8}",
        "omega" => "\u{3c9}",
        "Gamma" => "\u{393}",
        "Delta" => "\u{394}",
        "Theta" => "\u{398}",
        "Lambda" => "\u{39b}",
        "Xi" => "\u{39e}",
        "Pi" => "\u{3a0}",
        "Sigma" => "\u{3a3}",
        "Upsilon" => "\u{3a5}",
        "Phi" => "\u{3a6}",
        "Psi" => "\u{3a8}",
        "Omega" => "\u{3a9}",
        "pm" => "\u{b1}",
        "mp" => "\u{2213}",
        "times" => "\u{d7}",
        "div" => "\u{f7}",
        "cdot" => "\u{b7}",
        "ast" => "\u{2217}",
        "star" => "\u{22c6}",
        "circ" => "\u{2218}",
        "bullet" => "\u{2022}",
        "oplus" => "\u{2295}",
        "ominus" => "\u{2296}",
        "otimes" => "\u{2297}",
        "oslash" => "\u{2298}",
        "odot" => "\u{2299}",
        "bigcirc" => "\u{25cb}",
        "dagger" => "\u{2020}",
        "ddagger" => "\u{2021}",
        "amalg" => "\u{2a3f}",
        "uplus" => "\u{228e}",
        "sqcap" => "\u{2293}",
        "sqcup" => "\u{2294}",
        "bowtie" => "\u{22c8}",
        "Join" => "\u{22c8}",
        "ltimes" => "\u{22c9}",
        "rtimes" => "\u{22ca}",
        "leftouterjoin" => "\u{27d5}",
        "rightouterjoin" => "\u{27d6}",
        "fullouterjoin" => "\u{27d7}",
        "triangleleft" => "\u{25c1}",
        "triangleright" => "\u{25b7}",
        "wr" => "\u{2240}",
        "cap" => "\u{2229}",
        "cup" => "\u{222a}",
        "bigcap" => "\u{22c2}",
        "bigcup" => "\u{22c3}",
        "bigwedge" => "\u{22c0}",
        "bigvee" => "\u{22c1}",
        "bigsqcup" => "\u{2a06}",
        "biguplus" => "\u{2a04}",
        "bigoplus" => "\u{2a01}",
        "bigotimes" => "\u{2a02}",
        "bigodot" => "\u{2a00}",
        "setminus" => "\u{2216}",
        "in" => "\u{2208}",
        "notin" => "\u{2209}",
        "ni" => "\u{220b}",
        "subset" => "\u{2282}",
        "supset" => "\u{2283}",
        "subseteq" => "\u{2286}",
        "supseteq" => "\u{2287}",
        "sqsubset" => "\u{228f}",
        "sqsupset" => "\u{2290}",
        "sqsubseteq" => "\u{2291}",
        "sqsupseteq" => "\u{2292}",
        "prec" => "\u{227a}",
        "preceq" => "\u{227c}",
        "succ" => "\u{227b}",
        "succeq" => "\u{227d}",
        "ll" => "\u{226a}",
        "gg" => "\u{226b}",
        "le" => "\u{2264}",
        "leq" => "\u{2264}",
        "leqslant" => "\u{2264}",
        "ge" => "\u{2265}",
        "geq" => "\u{2265}",
        "geqslant" => "\u{2265}",
        "ne" => "\u{2260}",
        "neq" => "\u{2260}",
        "equiv" => "\u{2261}",
        "approx" => "\u{2248}",
        "sim" => "\u{223c}",
        "simeq" => "\u{2243}",
        "cong" => "\u{2245}",
        "asymp" => "\u{224d}",
        "doteq" => "\u{2250}",
        "propto" => "\u{221d}",
        "parallel" => "\u{2225}",
        "perp" => "\u{22a5}",
        "mid" => "\u{2223}",
        "vdash" => "\u{22a2}",
        "dashv" => "\u{22a3}",
        "models" => "\u{22a8}",
        "Vdash" => "\u{22a9}",
        "Vvdash" => "\u{22aa}",
        "nvdash" => "\u{22ac}",
        "nvDash" => "\u{22ad}",
        "forall" => "\u{2200}",
        "exists" => "\u{2203}",
        "nexists" => "\u{2204}",
        "neg" => "\u{ac}",
        "land" => "\u{2227}",
        "wedge" => "\u{2227}",
        "lor" => "\u{2228}",
        "vee" => "\u{2228}",
        "to" => "\u{2192}",
        "rightarrow" => "\u{2192}",
        "longrightarrow" => "\u{2192}",
        "leftarrow" => "\u{2190}",
        "longleftarrow" => "\u{2190}",
        "gets" => "\u{2190}",
        "leftrightarrow" => "\u{2194}",
        "longleftrightarrow" => "\u{2194}",
        "hookleftarrow" => "\u{21a9}",
        "hookrightarrow" => "\u{21aa}",
        "twoheadleftarrow" => "\u{219e}",
        "twoheadrightarrow" => "\u{21a0}",
        "leftharpoonup" => "\u{21bc}",
        "leftharpoondown" => "\u{21bd}",
        "rightharpoonup" => "\u{21c0}",
        "rightharpoondown" => "\u{21c1}",
        "rightleftharpoons" => "\u{21cc}",
        "leftrightharpoons" => "\u{21cb}",
        "nearrow" => "\u{2197}",
        "searrow" => "\u{2198}",
        "swarrow" => "\u{2199}",
        "nwarrow" => "\u{2196}",
        "rightsquigarrow" => "\u{21dd}",
        "leadsto" => "\u{21dd}",
        "Rightarrow" => "\u{21d2}",
        "Longrightarrow" => "\u{21d2}",
        "Leftarrow" => "\u{21d0}",
        "Longleftarrow" => "\u{21d0}",
        "Leftrightarrow" => "\u{21d4}",
        "Longleftrightarrow" => "\u{21d4}",
        "implies" => "\u{21d2}",
        "iff" => "\u{21d4}",
        "mapsto" => "\u{21a6}",
        "longmapsto" => "\u{21a6}",
        "uparrow" => "\u{2191}",
        "downarrow" => "\u{2193}",
        "partial" => "\u{2202}",
        "nabla" => "\u{2207}",
        "int" => "\u{222b}",
        "iint" => "\u{222c}",
        "iiint" => "\u{222d}",
        "oint" => "\u{222e}",
        "sum" => "\u{2211}",
        "prod" => "\u{220f}",
        "coprod" => "\u{2210}",
        "infty" => "\u{221e}",
        "emptyset" => "\u{2205}",
        "varnothing" => "\u{2205}",
        "angle" => "\u{2220}",
        "therefore" => "\u{2234}",
        "because" => "\u{2235}",
        "aleph" => "\u{2135}",
        "beth" => "\u{2136}",
        "gimel" => "\u{2137}",
        "daleth" => "\u{2138}",
        "top" => "\u{22a4}",
        "bot" => "\u{22a5}",
        "triangle" => "\u{25b3}",
        "square" => "\u{25a1}",
        "lozenge" => "\u{25ca}",
        "checkmark" => "\u{2713}",
        "complement" => "\u{2201}",
        "wp" => "\u{2118}",
        "prime" => "\u{2032}",
        "ldots" => "\u{2026}",
        "dots" => "\u{2026}",
        "cdots" => "\u{22ef}",
        "vdots" => "\u{22ee}",
        "ddots" => "\u{22f1}",
        "ell" => "\u{2113}",
        "hbar" => "\u{210f}",
        "Im" => "\u{2111}",
        "Re" => "\u{211c}",
        "langle" => "\u{27e8}",
        "rangle" => "\u{27e9}",
        "vert" => "|",
        "lvert" => "|",
        "rvert" => "|",
        "Vert" => "\u{2016}",
        "lVert" => "\u{2016}",
        "rVert" => "\u{2016}",
        "lbrace" => "{",
        "rbrace" => "}",
        "backslash" => "\\",
        "lfloor" => "\u{230a}",
        "rfloor" => "\u{230b}",
        "lceil" => "\u{2308}",
        "rceil" => "\u{2309}",
        "colon" => ":",
        _ => return None,
    })
}

/// The named operators pi renders with letter spacing.
const LATEX_NAMED_OPERATORS: &[&str] = &[
    "arccos", "arcsin", "arctan", "arg", "cos", "cosh", "cot", "coth", "csc", "deg", "det", "dim",
    "exp", "gcd", "hom", "inf", "ker", "lg", "lim", "liminf", "limsup", "ln", "log", "max", "min",
    "Pr", "sec", "sin", "sinh", "sup", "tan", "tanh",
];

/// The operators pi renders with bracketed, display-aware limits.
const LATEX_LIMIT_OPERATORS: &[&str] = &[
    "argmax", "argmin", "inf", "injlim", "lim", "liminf", "limsup", "max", "min", "projlim", "sup",
];

/// The symbols pi renders with display limits.
const LATEX_DISPLAY_LIMIT_SYMBOLS: &[&str] = &[
    "bigcap",
    "bigcup",
    "bigodot",
    "bigoplus",
    "bigotimes",
    "bigsqcup",
    "biguplus",
    "bigvee",
    "bigwedge",
    "coprod",
    "int",
    "iint",
    "iiint",
    "oint",
    "prod",
    "sum",
];

/// The relations pi pads with spaces.
const LATEX_RELATION_COMMANDS: &[&str] = &[
    "Leftarrow",
    "Leftrightarrow",
    "Longleftarrow",
    "Longleftrightarrow",
    "Longrightarrow",
    "Rightarrow",
    "Join",
    "Vdash",
    "Vvdash",
    "approx",
    "asymp",
    "bowtie",
    "cong",
    "dashv",
    "fullouterjoin",
    "doteq",
    "downarrow",
    "equiv",
    "ge",
    "geq",
    "geqslant",
    "gets",
    "gg",
    "hookleftarrow",
    "hookrightarrow",
    "iff",
    "implies",
    "in",
    "leadsto",
    "le",
    "leftarrow",
    "leftharpoondown",
    "leftharpoonup",
    "leftrightarrow",
    "leftrightharpoons",
    "leftouterjoin",
    "leq",
    "leqslant",
    "ll",
    "longleftarrow",
    "longleftrightarrow",
    "longmapsto",
    "longrightarrow",
    "ltimes",
    "mapsto",
    "mid",
    "models",
    "ne",
    "nearrow",
    "neq",
    "ni",
    "notin",
    "nvdash",
    "nvDash",
    "nwarrow",
    "parallel",
    "perp",
    "prec",
    "preceq",
    "propto",
    "rightharpoondown",
    "rightharpoonup",
    "rightleftharpoons",
    "rightouterjoin",
    "rightarrow",
    "rightsquigarrow",
    "rtimes",
    "searrow",
    "sim",
    "simeq",
    "sqsubset",
    "sqsubseteq",
    "sqsupset",
    "sqsupseteq",
    "subset",
    "subseteq",
    "succ",
    "succeq",
    "supset",
    "supseteq",
    "swarrow",
    "to",
    "triangleleft",
    "triangleright",
    "twoheadleftarrow",
    "twoheadrightarrow",
    "uparrow",
    "vdash",
];

/// The commands pi renders as one space.
const LATEX_SPACING_COMMANDS: &[&str] = &[
    ",",
    ":",
    ";",
    " ",
    ">",
    "enspace",
    "enskip",
    "medspace",
    "quad",
    "qquad",
    "thickspace",
    "thinspace",
];

/// The commands pi renders as a trimming space.
const LATEX_NEGATIVE_SPACING_COMMANDS: &[&str] =
    &["!", "negmedspace", "negthickspace", "negthinspace"];

/// The font switches pi drops.
const LATEX_FONT_SWITCH_COMMANDS: &[&str] = &["bf", "cal", "it", "rm", "sf", "sl", "tt"];

/// The style commands pi drops.
const LATEX_IGNORED_COMMANDS: &[&str] = &[
    "displaystyle",
    "limits",
    "nolimits",
    "scriptstyle",
    "scriptscriptstyle",
    "textstyle",
];

/// The delimiter size commands pi drops.
const LATEX_SIZE_COMMANDS: &[&str] = &[
    "big", "Big", "bigg", "Bigg", "bigl", "Bigl", "biggl", "Biggl", "bigr", "Bigr", "biggr",
    "Biggr",
];

/// The commands pi renders as their argument.
const LATEX_PLAIN_WRAPPERS: &[&str] = &[
    "emph",
    "mathcal",
    "mathbf",
    "mathfrak",
    "mathit",
    "mathrm",
    "mathnormal",
    "mathscr",
    "mathsf",
    "mathtt",
    "mathup",
    "mbox",
    "overbrace",
    "pmb",
    "smash",
    "substack",
    "text",
    "textbf",
    "textit",
    "textmd",
    "textnormal",
    "textrm",
    "textsc",
    "textsf",
    "textsl",
    "texttt",
    "textup",
    "underbrace",
    "bm",
    "boldsymbol",
];

/// The `\not` negations pi maps to a precomposed symbol.
fn latex_negated_symbol(character: char) -> Option<char> {
    Some(match character {
        '<' => '\u{226e}',
        '>' => '\u{226f}',
        '=' => '\u{2260}',
        '\u{2208}' => '\u{2209}',
        '\u{220b}' => '\u{220c}',
        '\u{2223}' => '\u{2224}',
        '\u{2225}' => '\u{2226}',
        '\u{223c}' => '\u{2241}',
        '\u{2243}' => '\u{2244}',
        '\u{2245}' => '\u{2247}',
        '\u{2248}' => '\u{2249}',
        '\u{2261}' => '\u{2262}',
        '\u{2264}' => '\u{2270}',
        '\u{2265}' => '\u{2271}',
        '\u{227a}' => '\u{2280}',
        '\u{227b}' => '\u{2281}',
        '\u{2282}' => '\u{2284}',
        '\u{2283}' => '\u{2285}',
        '\u{2286}' => '\u{2288}',
        '\u{2287}' => '\u{2289}',
        '\u{22a2}' => '\u{22ac}',
        '\u{22a8}' => '\u{22ad}',
        '\u{2194}' => '\u{21ae}',
        '\u{2190}' => '\u{219a}',
        '\u{2192}' => '\u{219b}',
        '\u{21d2}' => '\u{21cf}',
        '\u{21d0}' => '\u{21cd}',
        '\u{21d4}' => '\u{21ce}',
        '\u{227c}' => '\u{22e0}',
        '\u{227d}' => '\u{22e1}',
        _ => return None,
    })
}

/// The blackboard letters `\mathbb` maps.
fn latex_blackboard(character: char) -> Option<char> {
    Some(match character {
        'C' => '\u{2102}',
        'H' => '\u{210d}',
        'N' => '\u{2115}',
        'P' => '\u{2119}',
        'Q' => '\u{211a}',
        'R' => '\u{211d}',
        'Z' => '\u{2124}',
        _ => return None,
    })
}

/// The characters pi renders above the baseline.
fn latex_superscript(character: char) -> Option<char> {
    Some(match character {
        '0' => '\u{2070}',
        '1' => '\u{b9}',
        '2' => '\u{b2}',
        '3' => '\u{b3}',
        '4' => '\u{2074}',
        '5' => '\u{2075}',
        '6' => '\u{2076}',
        '7' => '\u{2077}',
        '8' => '\u{2078}',
        '9' => '\u{2079}',
        '+' => '\u{207a}',
        '-' => '\u{207b}',
        '=' => '\u{207c}',
        '(' => '\u{207d}',
        ')' => '\u{207e}',
        'a' => '\u{1d43}',
        'b' => '\u{1d47}',
        'c' => '\u{1d9c}',
        'd' => '\u{1d48}',
        'e' => '\u{1d49}',
        'f' => '\u{1da0}',
        'g' => '\u{1d4d}',
        'h' => '\u{2b0}',
        'i' => '\u{2071}',
        'j' => '\u{2b2}',
        'k' => '\u{1d4f}',
        'l' => '\u{2e1}',
        'm' => '\u{1d50}',
        'n' => '\u{207f}',
        'o' => '\u{1d52}',
        'p' => '\u{1d56}',
        'r' => '\u{2b3}',
        's' => '\u{2e2}',
        't' => '\u{1d57}',
        'u' => '\u{1d58}',
        'v' => '\u{1d5b}',
        'w' => '\u{2b7}',
        'x' => '\u{2e3}',
        'y' => '\u{2b8}',
        'z' => '\u{1dbb}',
        _ => return None,
    })
}

/// The characters pi renders below the baseline.
fn latex_subscript(character: char) -> Option<char> {
    Some(match character {
        '0' => '\u{2080}',
        '1' => '\u{2081}',
        '2' => '\u{2082}',
        '3' => '\u{2083}',
        '4' => '\u{2084}',
        '5' => '\u{2085}',
        '6' => '\u{2086}',
        '7' => '\u{2087}',
        '8' => '\u{2088}',
        '9' => '\u{2089}',
        '+' => '\u{208a}',
        '-' => '\u{208b}',
        '=' => '\u{208c}',
        '(' => '\u{208d}',
        ')' => '\u{208e}',
        'a' => '\u{2090}',
        'e' => '\u{2091}',
        'h' => '\u{2095}',
        'i' => '\u{1d62}',
        'j' => '\u{2c7c}',
        'k' => '\u{2096}',
        'l' => '\u{2097}',
        'm' => '\u{2098}',
        'n' => '\u{2099}',
        'o' => '\u{2092}',
        'p' => '\u{209a}',
        'r' => '\u{1d63}',
        's' => '\u{209b}',
        't' => '\u{209c}',
        'u' => '\u{1d64}',
        'v' => '\u{1d65}',
        'x' => '\u{2093}',
        _ => return None,
    })
}

/// The combining marks the accent commands append to a single character.
fn latex_accent_mark(command: &str) -> Option<&'static str> {
    Some(match command {
        "acute" => "\u{301}",
        "bar" => "\u{305}",
        "breve" => "\u{306}",
        "check" => "\u{30c}",
        "ddot" => "\u{308}",
        "dot" => "\u{307}",
        "grave" => "\u{300}",
        "hat" => "\u{302}",
        "mathring" => "\u{30a}",
        "overleftarrow" => "\u{20d6}",
        "overleftrightarrow" => "\u{20e1}",
        "overline" => "\u{305}",
        "overrightarrow" => "\u{20d7}",
        "tilde" => "\u{303}",
        "underline" => "\u{332}",
        "vec" => "\u{20d7}",
        "widehat" => "\u{302}",
        "widetilde" => "\u{303}",
        _ => return None,
    })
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
            "\\*not italic\\* and \\`not code\\` and a\\\\b and \\#not a heading\n",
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
    fn html_blocks_render_the_same_cells_as_the_frozen_renderer() {
        assert_oracle(
            "html block",
            "<div>\n*not italic*\n</div>\n\n<!-- hidden comment -->\n\nvisible text\n",
        );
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
    fn markdown_partial_code_fences_are_literal() {
        let rendered = render_markdown_text("```rust\nfn main() {}\n``", 80);
        let lines = plain_lines(&rendered);
        assert_eq!(lines, ["```rust", "  fn main() {}", "```"]);
    }

    #[test]
    fn markdown_block_spacing_and_html_blocks_are_literal() {
        let rendered = render_markdown_text("paragraph\n### Heading\n", 80);
        assert_eq!(plain_lines(&rendered), ["paragraph", "", "### Heading"]);

        let rendered = render_markdown_text("<div>\n*not italic*\n</div>\n", 80);
        assert_eq!(plain_lines(&rendered), ["<div>", "*not italic*", "</div>"]);
    }

    /// pi 1.5.2 `renderLatex` output, captured from the installed package.
    const PI_LATEX: [(&str, bool, Option<&str>); 32] = [
        (
            "\\alpha + \\beta = \\gamma",
            false,
            Some("\u{3b1} + \u{3b2} = \u{3b3}"),
        ),
        ("a_b^2", false, Some("a_b\u{b2}")),
        ("\\frac{a}{b}", false, Some("a/b")),
        ("\\sqrt{x}", false, Some("\u{221a}x")),
        ("\\sqrt[3]{x+1}", false, Some("\u{221b}(x+1)")),
        ("\\int_0^1", false, Some("\u{222b}\u{2080}\u{b9}")),
        (
            "\\int_0^1 x^2\\,dx",
            false,
            Some("\u{222b}\u{2080}\u{b9} x\u{b2} dx"),
        ),
        (
            "\\sum_{i=1}^{n} i^2",
            false,
            Some("\u{2211}\u{1d62}\u{208c}\u{2081}\u{207f} i\u{b2}"),
        ),
        (
            "\\sum_{i=1}^{n} i^2",
            true,
            Some(" n\n \u{2211}  i\u{b2}\ni=1"),
        ),
        ("\\frac{a}{b}", true, Some("a\n\u{2500}\nb")),
        (
            "\\frac{a_1 + a_2}{b_1 + b_2}",
            true,
            Some(
                "a\u{2081} + a\u{2082}\n\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\nb\u{2081} + b\u{2082}",
            ),
        ),
        ("x^{a_b}", true, Some(" a\n  b\nx")),
        ("x^2", true, Some("x\u{b2}")),
        ("\\lim_{x \\to 0} f(x)", false, Some("lim[x\u{2192}0] f(x)")),
        ("\\lim_{x \\to 0} f(x)", true, Some("lim f(x)\nx\u{2192}0")),
        (
            "\\begin{pmatrix} a & b \\\\ c & d \\end{pmatrix}",
            true,
            Some("\u{239b} a \u{2502} b \u{239e}\n\u{239d} c \u{2502} d \u{23a0}"),
        ),
        (
            "\\begin{pmatrix} a & b \\\\ c & d \\end{pmatrix}",
            false,
            Some("\u{239b} a \u{2502} b \u{239e}\n\u{239d} c \u{2502} d \u{23a0}"),
        ),
        (
            "\\begin{bmatrix} 1 \\\\ 2 \\\\ 3 \\end{bmatrix}",
            true,
            Some("\u{23a1} 1 \u{23a4}\n\u{23a2} 2 \u{23a5}\n\u{23a3} 3 \u{23a6}"),
        ),
        (
            "\\begin{cases} a & x \\\\ b & y \\end{cases}",
            true,
            Some("\u{23a7} a if x\n\u{23a8}\n\u{23a9} b if y"),
        ),
        (
            "\\begin{aligned} a &= b \\\\ c &= d \\end{aligned}",
            true,
            Some("a = b\nc = d"),
        ),
        (
            "\\mathbb{R} \\times \\mathbb{N}",
            false,
            Some("\u{211d} \u{d7} \u{2115}"),
        ),
        ("\\hat{x} + \\vec{v}", false, Some("x\u{302} + v\u{20d7}")),
        ("\\not\\in", false, Some("\u{2209}")),
        ("\\text{hello world}", false, Some("hello world")),
        ("\\binom{n}{k}", false, Some("(n choose k)")),
        ("\\boxed{x^2}", false, Some("[x\u{b2}]")),
        ("\\operatorname{sinc}(x)", false, Some("sinc (x)")),
        ("\\sin x + \\cos y", false, Some("sin x + cos y")),
        (
            "a_1 + a_2 + a_3 + a_4 + a_5 + a_6 + a_7 + a_8 + a_9 + a_{10} + a_{11} + a_{12}",
            false,
            Some(
                "a\u{2081} + a\u{2082} + a\u{2083} + a\u{2084} + a\u{2085} + a\u{2086} + a\u{2087} + a\u{2088} + a\u{2089} + a\u{2081}\u{2080} + a\u{2081}\u{2081} + a\u{2081}\u{2082}",
            ),
        ),
        ("\\unknowncmd{x}", false, None),
        ("x^", false, None),
        ("", false, Some("")),
    ];

    /// pi 1.5.2 `Markdown` rows, captured with an unstyled theme at 40 and 80 columns.
    const PI_MARKDOWN: [(&str, &[&str], &[&str]); 17] = [
        // inline symbols
        (
            "Inline $\\alpha + \\beta = \\gamma$ math.\n",
            &["Inline \u{3b1} + \u{3b2} = \u{3b3} math."],
            &["Inline \u{3b1} + \u{3b2} = \u{3b3} math."],
        ),
        // inline scripts
        (
            "Sum $\\sum_{i=1}^{n} i^2$ and $a_b^2$ and $\\frac{a}{b}$ and $\\sqrt{x+1}$.\n",
            &[
                "Sum \u{2211}\u{1d62}\u{208c}\u{2081}\u{207f} i\u{b2} and a_b\u{b2} and a/b and",
                "\u{221a}(x+1).",
            ],
            &[
                "Sum \u{2211}\u{1d62}\u{208c}\u{2081}\u{207f} i\u{b2} and a_b\u{b2} and a/b and \u{221a}(x+1).",
            ],
        ),
        // inline integral
        (
            "See $\\int_0^1 x^2\\,dx$ here.\n",
            &["See \u{222b}\u{2080}\u{b9} x\u{b2} dx here."],
            &["See \u{222b}\u{2080}\u{b9} x\u{b2} dx here."],
        ),
        // nested scripts
        (
            "Nested $x^{a_b}$ and $a_b^2$.\n",
            &["Nested x^(a_b) and a_b\u{b2}."],
            &["Nested x^(a_b) and a_b\u{b2}."],
        ),
        // dollar guards
        (
            "Keep $HOME and $A_1 plus $5 and $10 and `$code$`.\n",
            &["Keep $HOME and $A_1 plus $5 and $10 and", "$code$."],
            &["Keep $HOME and $A_1 plus $5 and $10 and $code$."],
        ),
        // unsupported inline
        (
            "Value $\\unknowncmd{x}$ here.\n",
            &["Value $\\unknowncmd{x}$ here."],
            &["Value $\\unknowncmd{x}$ here."],
        ),
        // inline matrix
        (
            "Inline $\\begin{pmatrix} a & b \\\\ c & d \\end{pmatrix}$ text.\n",
            &[
                "Inline \u{239b} a \u{2502} b \u{239e}",
                "\u{239d} c \u{2502} d \u{23a0} text.",
            ],
            &[
                "Inline \u{239b} a \u{2502} b \u{239e}",
                "\u{239d} c \u{2502} d \u{23a0} text.",
            ],
        ),
        // display fraction
        (
            "$$\n\\frac{a}{b}\n$$\n",
            &["a", "\u{2500}", "b"],
            &["a", "\u{2500}", "b"],
        ),
        // display sum
        (
            "$$\n\\sum_{i=1}^{n} i^2\n$$\n",
            &[" n", " \u{2211}  i\u{b2}", "i=1"],
            &[" n", " \u{2211}  i\u{b2}", "i=1"],
        ),
        // display limits
        (
            "$$\n\\lim_{x \\to 0} f(x)\n$$\n",
            &["lim f(x)", "x\u{2192}0"],
            &["lim f(x)", "x\u{2192}0"],
        ),
        // display matrix
        (
            "$$\n\\begin{pmatrix} a & b \\\\ c & d \\end{pmatrix}\n$$\n",
            &[
                "\u{239b} a \u{2502} b \u{239e}",
                "\u{239d} c \u{2502} d \u{23a0}",
            ],
            &[
                "\u{239b} a \u{2502} b \u{239e}",
                "\u{239d} c \u{2502} d \u{23a0}",
            ],
        ),
        // display then text
        (
            "$$\n\\frac{a}{b}\n$$\nAfter the formula.\n",
            &["a", "\u{2500}", "b", "", "After the formula."],
            &["a", "\u{2500}", "b", "", "After the formula."],
        ),
        // bracket display
        ("\\[\n\\sqrt{x}\n\\]\n", &["\u{221a}x"], &["\u{221a}x"]),
        // indented display
        (
            "  $$\n\\frac{a}{b}\n$$\n",
            &["a", "\u{2500}", "b"],
            &["a", "\u{2500}", "b"],
        ),
        // unsupported display
        (
            "$$\n\\unknowncmd{x}\n$$\n",
            &["$$", "\\unknowncmd{x}", "$$"],
            &["$$", "\\unknowncmd{x}", "$$"],
        ),
        // two displays
        ("$$\na\n$$\n\n$$\nb\n$$\n", &["a", "", "b"], &["a", "", "b"]),
        // wide display
        (
            "$$\n\\frac{a_{1} + a_{2} + a_{3} + a_{4} + a_{5} + a_{6} + a_{7} + a_{8} + a_{9} + a_{10} + a_{11} + a_{12}}{b}\n$$\n",
            &[
                "$$",
                "\\frac{a_{1} + a_{2} + a_{3} + a_{4} +",
                "a_{5} + a_{6} + a_{7} + a_{8} + a_{9} +",
                "a_{10} + a_{11} + a_{12}}{b}",
                "$$",
            ],
            &[
                "a\u{2081} + a\u{2082} + a\u{2083} + a\u{2084} + a\u{2085} + a\u{2086} + a\u{2087} + a\u{2088} + a\u{2089} + a\u{2081}\u{2080} + a\u{2081}\u{2081} + a\u{2081}\u{2082}",
                "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}",
                "                             b",
            ],
        ),
    ];

    #[test]
    fn latex_renderer_matches_pi() {
        for (source, display, expected) in PI_LATEX {
            assert_eq!(
                render_latex(source, display).as_deref(),
                expected,
                "renderLatex({source:?}, display: {display})"
            );
        }
    }

    /// The rows the transcript paints for a segment, as plain text.
    fn painted_lines(text: &str, width: usize) -> Vec<String> {
        let rows = shown_rows(text, width);
        strip_terminal_sequences(&to_ansi(&rows))
            .lines()
            .map(|line| line.trim_end().to_owned())
            .collect()
    }

    #[test]
    fn markdown_latex_paints_the_rows_pi_paints() {
        for (document, narrow, wide) in PI_MARKDOWN {
            for (width, expected) in [(40, narrow), (80, wide)] {
                assert_eq!(
                    painted_lines(document, width),
                    expected,
                    "document {document:?} at {width} columns"
                );
            }
        }
    }

    #[test]
    fn markdown_mermaid_td_renders_vertical_boxes() {
        init_test_theme();
        let lines = painted_lines("```mermaid\ngraph TD\n  A[Start] --> B{Ready?}\n```\n", 40);
        assert_eq!(
            lines,
            [
                "  ┌───────┐",
                "  │ Start │",
                "  └───────┘",
                "      │",
                "      ▼",
                "  ┌────────┐",
                "  │ Ready? │",
                "  └────────┘",
            ]
        );
    }

    #[test]
    fn markdown_mermaid_td_renders_edge_labels_on_the_connector() {
        init_test_theme();
        let lines = painted_lines("```mermaid\ngraph TD\nA -- go --> B\n```\n", 40);
        assert_eq!(
            lines,
            [
                "  ┌───┐",
                "  │ A │",
                "  └───┘",
                "    │ go",
                "    ▼",
                "  ┌───┐",
                "  │ B │",
                "  └───┘",
            ]
        );
    }

    #[test]
    fn markdown_mermaid_lr_renders_horizontal_boxes() {
        init_test_theme();
        let lines = painted_lines("```mermaid\nflowchart LR\nA[Start] --> B[End]\n```\n", 40);
        assert_eq!(
            lines,
            [
                "  ┌───────┐   ┌─────┐",
                "  │ Start │──▶│ End │",
                "  └───────┘   └─────┘",
            ]
        );
    }

    #[test]
    fn markdown_mermaid_lr_renders_edge_labels() {
        init_test_theme();
        let lines = painted_lines("```mermaid\ngraph LR\nA -->|yes| B\n```\n", 40);
        assert_eq!(
            lines,
            [
                "  ┌───┐        ┌───┐",
                "  │ A │─ yes ─▶│ B │",
                "  └───┘        └───┘",
            ]
        );
    }

    #[test]
    fn markdown_mermaid_lr_falls_back_to_vertical_when_too_wide() {
        init_test_theme();
        let lines = painted_lines("```mermaid\nflowchart LR\nA[Start] --> B[End]\n```\n", 12);
        assert_eq!(
            lines,
            [
                "  ┌───────┐",
                "  │ Start │",
                "  └───────┘",
                "      │",
                "      ▼",
                "  ┌─────┐",
                "  │ End │",
                "  └─────┘",
            ]
        );
    }

    #[test]
    fn markdown_unsupported_mermaid_keeps_the_code_block() {
        init_test_theme();
        let lines = painted_lines("```mermaid\nsequenceDiagram\nA->>B: hi\n```\n", 80);
        assert_eq!(
            lines,
            ["```mermaid", "  sequenceDiagram", "  A->>B: hi", "```"]
        );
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
