//! Helpers for building ratatui lines from styled spans.

use std::borrow::Cow;

use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation;

#[cfg(test)]
use crate::wrap_text;
use crate::{
    grapheme_width, parse_osc8_sequence, terminal_escape_sequence_len,
    widgets::ansi::{SgrState, link_parts, sgr_params},
};
use vanora_core::ansi::{sequence_len, unterminated_len};

/// The row an empty transcript slot paints.
pub(crate) static EMPTY_LINE: Line<'static> = Line {
    style: Style::new(),
    alignment: None,
    spans: Vec::new(),
};

/// A span for text that carries no theme color.
pub(crate) fn plain(text: impl Into<Cow<'static, str>>) -> Span<'static> {
    span(crate::theme::style(None, None), text)
}

pub(crate) fn span(style: Style, text: impl Into<Cow<'static, str>>) -> Span<'static> {
    Span::styled(text, style)
}

pub(crate) fn line(spans: Vec<Span<'static>>) -> Line<'static> {
    Line::from(spans)
}

/// The collapsed reasoning run: one italic row in the `thinkingText` colour behind a `✻` mark.
///
/// The label is a control that shows the run when clicked, not text the agent wrote, so a
/// selection skips it and a copy leaves its row out.
pub(crate) fn thinking_label() -> Line<'static> {
    line(vec![
        span(frame_decoration(crate::theme::fg("thinkingText")), "✻ "),
        span(
            frame_decoration(crate::theme::fg("thinkingText").add_modifier(Modifier::ITALIC)),
            "Thinking…",
        ),
    ])
}

/// Row metadata that rides on span styles, in `sub_modifier` bits no renderer uses.
///
/// A span's `sub_modifier` only removes attributes the cell would otherwise carry, and none of the
/// TUI's styles ever add these, so setting them changes nothing on screen. They survive wrapping,
/// clipping and restyling, which is what lets the copy path and the selection highlight tell the
/// frame a widget draws from the text inside it, and a soft-wrapped row from a real line break.
///
/// A span tagged [`DECORATION_TAG`] is a frame glyph: never copied, never highlighted. With
/// [`FRAME_ROW_TAG`] as well it belongs to a border row, which a copy leaves out entirely when it
/// holds no text. An empty span tagged [`WRAP_TAG`] opens a row the wrapper continued from the row
/// above, and [`WRAP_SPACE_TAG`] says the wrap dropped a space there.
const DECORATION_TAG: Modifier = Modifier::RAPID_BLINK;
const FRAME_ROW_TAG: Modifier = Modifier::SLOW_BLINK;
const WRAP_TAG: Modifier = Modifier::HIDDEN;
const WRAP_SPACE_TAG: Modifier = Modifier::SLOW_BLINK;

/// `style` marked as a frame glyph: painted as usual, left out of a copy and the highlight.
pub(crate) fn decoration(style: Style) -> Style {
    style.remove_modifier(DECORATION_TAG)
}

/// `style` marked as the frame glyph of a border row: a copy leaves out the whole row when the
/// border carries no text of its own.
pub(crate) fn frame_decoration(style: Style) -> Style {
    style.remove_modifier(DECORATION_TAG | FRAME_ROW_TAG)
}

/// Whether `style` marks a frame glyph.
pub(crate) fn is_decoration(style: Style) -> bool {
    style.sub_modifier.contains(DECORATION_TAG)
}

/// The zero-width span that opens a row the wrapper continued; `space` says it dropped a space.
fn wrap_marker(space: bool) -> Span<'static> {
    let tag = if space {
        WRAP_TAG | WRAP_SPACE_TAG
    } else {
        WRAP_TAG
    };
    Span::styled("", Style::new().remove_modifier(tag))
}

/// Translate the SDK's copy metadata to the marks the transcript wrapper preserves.
pub(super) fn mark_markdown_copy(
    line: &mut Line<'static>,
    mapping: &vanora_tui_sdk::markdown::RowMapping,
) {
    let columns = &mapping.columns;
    let frame = !columns.is_empty() && columns.iter().all(|span| !span.copy);
    if frame
        && columns.iter().map(|span| span.bytes.len()).sum::<usize>()
            == line
                .spans
                .iter()
                .map(|span| span.content.len())
                .sum::<usize>()
    {
        for span in &mut line.spans {
            span.style = frame_decoration(span.style);
        }
    } else if columns.iter().any(|span| !span.copy) {
        let mut decorations = columns
            .chunk_by(|a, b| a.copy == b.copy && a.bytes.end == b.bytes.start)
            .filter(|chunk| !chunk[0].copy)
            .map(|chunk| chunk[0].bytes.start..chunk[chunk.len() - 1].bytes.end)
            .peekable();
        let spans = std::mem::take(&mut line.spans);
        // The SDK usually separates decorations from text already. Reserve room for those
        // spans without leaving geometric growth slack in every cached code row.
        line.spans.reserve_exact(spans.len());
        let mut offset = 0;
        for mut span in spans {
            let end = offset + span.content.len();
            if decorations.peek().is_none_or(|range| range.start >= end) {
                line.spans.push(span);
            } else if let Some(range) = decorations
                .peek()
                .filter(|range| range.start <= offset && range.end >= end)
            {
                span.style = if frame {
                    frame_decoration(span.style)
                } else {
                    decoration(span.style)
                };
                line.spans.push(span);
                if range.end == end {
                    decorations.next();
                }
            } else {
                let mut start = offset;
                while let Some(range) = decorations.peek().filter(|range| range.start < end) {
                    if start < range.start {
                        line.spans.push(Span::styled(
                            span.content[start - offset..range.start - offset].to_owned(),
                            span.style,
                        ));
                    }
                    let marked_from = start.max(range.start);
                    let marked_to = end.min(range.end);
                    let style = if frame {
                        frame_decoration(span.style)
                    } else {
                        decoration(span.style)
                    };
                    line.spans.push(Span::styled(
                        span.content[marked_from - offset..marked_to - offset].to_owned(),
                        style,
                    ));
                    start = marked_to;
                    if end < range.end {
                        break;
                    }
                    decorations.next();
                }
                if start < end {
                    line.spans.push(Span::styled(
                        span.content[start - offset..].to_owned(),
                        span.style,
                    ));
                }
            }
            offset = end;
        }
    }
    if let Some(join) = &mapping.join {
        line.spans.insert(0, wrap_marker(!join.is_empty()));
    }
}

/// Stands in, one per column, for a frame glyph in a row's copy text, so the columns of the row
/// still line up with the screen while a copy can drop them.
pub(crate) const COPY_DECORATION: char = '\u{f8ff}';
/// Opens the copy text of a border row (zero width).
pub(crate) const COPY_FRAME_ROW: char = '\u{2063}';
/// Opens the copy text of a row the wrapper continued without a space (zero width).
pub(crate) const COPY_JOIN: char = '\u{2060}';
/// Opens the copy text of a row the wrapper continued at a space it dropped (zero width).
pub(crate) const COPY_JOIN_SPACE: char = '\u{200b}';

/// The text a selection reads from `line`: its visible text, with every frame glyph replaced by
/// [`COPY_DECORATION`] (one per column) and the row's wrap and border markers in front.
///
/// The markers are zero-width, so a column of the copy text is still a column of the screen;
/// [`copied_text`] turns the rows a selection covers into the text it copies.
pub(crate) fn copy_row_text(line: &Line<'_>) -> String {
    let mut prefix = String::new();
    let mut body = String::new();
    for span in &line.spans {
        let tags = span.style.sub_modifier;
        if span.content.is_empty() {
            if tags.contains(WRAP_TAG) && !tags.contains(DECORATION_TAG) {
                prefix.push(if tags.contains(WRAP_SPACE_TAG) {
                    COPY_JOIN_SPACE
                } else {
                    COPY_JOIN
                });
            }
            continue;
        }
        let visible = crate::visible_span_text(&span.content);
        if tags.contains(DECORATION_TAG) {
            if tags.contains(FRAME_ROW_TAG) && !prefix.contains(COPY_FRAME_ROW) {
                prefix.push(COPY_FRAME_ROW);
            }
            for grapheme in visible.graphemes(true) {
                for _ in 0..grapheme_width(grapheme) {
                    body.push(COPY_DECORATION);
                }
            }
        } else {
            body.push_str(&visible);
        }
    }
    if prefix.is_empty() {
        return body;
    }
    prefix.push_str(&body);
    prefix
}

/// The text a selection copies from the slices it took of `rows` (each a row's copy text and the
/// part of it the selection covers).
///
/// Frame glyphs are left out, a border row with no text of its own is left out entirely, and a
/// row the wrapper continued joins the row above it again (with the space the wrap dropped), so
/// the copy keeps the line breaks of the text rather than the ones the screen width made.
pub(crate) fn copied_text<'a>(rows: impl IntoIterator<Item = (&'a str, String)>) -> String {
    copied_text_with_joins(rows.into_iter().map(|(row, slice)| (row, slice, None)))
}

pub(crate) fn copied_text_with_joins<'a>(
    rows: impl IntoIterator<Item = (&'a str, String, Option<&'a str>)>,
) -> String {
    let mut copied = String::new();
    let mut first = true;
    for (row, mut slice, join) in rows {
        slice.retain(|character| {
            !matches!(
                character,
                COPY_DECORATION | COPY_FRAME_ROW | COPY_JOIN | COPY_JOIN_SPACE
            )
        });
        let text = slice.trim_end_matches(' ');
        if row.contains(COPY_FRAME_ROW) && text.trim().is_empty() {
            continue;
        }
        if first {
            copied.push_str(text);
            first = false;
        } else if let Some(join) = join {
            copied.push_str(join);
            copied.push_str(text);
        } else if row.contains(COPY_JOIN_SPACE) {
            if !copied.ends_with(' ') && !text.is_empty() {
                copied.push(' ');
            }
            copied.push_str(text);
        } else if row.contains(COPY_JOIN) {
            copied.push_str(text);
        } else {
            copied.push('\n');
            copied.push_str(text);
        }
    }
    copied
}

/// The columns a [`framed_box`] takes around its rows: `│ ` on the left and ` │` on the right.
pub(crate) const FRAME_COLUMNS: usize = 4;

/// Frames `body` in a rounded box whose rows are `inner` columns wide.
///
/// The top border carries `title` after a `─` lead (or `corner`, when given, in its place); the
/// bottom border carries `meta` near its right end in the `dim` color. A body row wider than the
/// box wraps inside it. The box ends on a blank row, so the block after it never touches the
/// bottom border.
pub(crate) fn framed_box(
    title: Vec<Span<'static>>,
    body: &[Line<'static>],
    meta: Option<Span<'static>>,
    border: Style,
    corner: Option<&'static str>,
    inner: usize,
) -> Vec<Line<'static>> {
    let width = inner + FRAME_COLUMNS;
    // The border glyphs and rails are frame decoration: a copy keeps the title and the rows
    // between the rails, and drops the bottom border with the meta text it carries.
    let rail = decoration(border);
    let edge = frame_decoration(border);
    // `╭─ ` + title + ` ` + fill + `╮`, with at least one fill cell.
    let title_room = width.saturating_sub(6);
    let title = clip(line(title), u16::try_from(title_room).unwrap_or(u16::MAX));
    let title_width = line_width(&title);
    let mut top = vec![span(edge, corner.unwrap_or("╭─ "))];
    top.extend(title.spans);
    top.push(span(
        edge,
        format!(" {}╮", "─".repeat(width.saturating_sub(5 + title_width))),
    ));
    let mut lines = Vec::with_capacity(body.len() + 3);
    lines.push(line(top));
    for row in wrap_lines(body, inner) {
        let used = line_width(&row);
        let mut spans = vec![span(rail, "│ ")];
        spans.extend(row.spans);
        spans.push(plain(" ".repeat(inner.saturating_sub(used))));
        spans.push(span(rail, " │"));
        lines.push(line(spans));
    }
    let meta_width = meta
        .as_ref()
        .map_or(0, |meta| crate::display_width(meta.content.as_ref()));
    let bottom = match meta {
        Some(mut meta) if meta_width + 6 <= width => {
            meta.style = frame_decoration(meta.style);
            vec![
                span(edge, format!("╰{} ", "─".repeat(width - 5 - meta_width))),
                meta,
                span(edge, " ─╯"),
            ]
        }
        _ => vec![span(
            edge,
            format!("╰{}╯", "─".repeat(width.saturating_sub(2))),
        )],
    };
    lines.push(line(bottom));
    lines.push(line(Vec::new()));
    lines
}

/// Wraps `lines` to `width` columns, one output row per wrapped row.
///
/// Each line is one logical row and carries no newline. A line that has to wrap loses the trailing
/// whitespace of its rows, drops the space it wraps at, breaks words and CJK the way the ANSI
/// wrapper broke them, and keeps a hyperlink label linkable on every row it lands on.
pub(crate) fn wrap_lines(lines: &[Line<'static>], width: usize) -> Vec<Line<'static>> {
    let mut wrapped = Vec::with_capacity(lines.len());
    for line in lines {
        wrap_line_into(line, width, &mut wrapped);
    }
    wrapped
}

/// The text and hyperlink boundaries borrow the source line until a row
/// is painted. Only the final spans need owned strings.
struct Glyph<'a> {
    column: usize,
    text: &'a str,
    style: Style,
    width: usize,
    whitespace: bool,
    cjk: bool,
    link: Option<usize>,
}

type Link<'a> = (&'a str, &'a str);

/// Append the wrapped rows directly to the caller's transcript buffer.
pub(crate) fn wrap_line_into(source: &Line<'static>, width: usize, rows: &mut Vec<Line<'static>>) {
    wrap_line_with(source, width, false, |line, _, _| {
        rows.push(line.into_owned())
    });
}

/// Report each visual row's original display columns alongside its text.
pub(crate) fn wrap_line_with<'a>(
    source: &'a Line<'static>,
    width: usize,
    track_join: bool,
    mut append: impl FnMut(Cow<'a, Line<'static>>, std::ops::Range<usize>, Option<String>),
) {
    let width = width.max(1);
    if let Some(columns) = fitted_width(source, width) {
        append(Cow::Borrowed(source), 0..columns, None);
        return;
    }

    let (glyphs, links) = glyphs_of(source);
    let total = glyphs.last().map_or(0, |glyph| glyph.column + glyph.width);
    let column_at = |index: usize| glyphs.get(index).map_or(total, |glyph| glyph.column);
    let mut previous_end = 0;
    let mut emit = |first: usize, last, join: Option<bool>| {
        let visible_end = glyphs[first..last]
            .iter()
            .rposition(|glyph| !glyph.whitespace)
            .map(|last| first + last + 1);
        // The wrapper drops trailing or overflowing whitespace. Keep the
        // actual omitted text for mapped rows that are copied later.
        let omitted = join.filter(|_| track_join).map(|_| {
            glyphs[previous_end.min(first)..first]
                .iter()
                .filter(|glyph| !is_decoration(glyph.style))
                .map(|glyph| glyph.text)
                .collect()
        });
        previous_end = visible_end.unwrap_or(first);
        let visible_end = visible_end.unwrap_or(first);
        append(
            Cow::Owned(row_line(&glyphs[first..visible_end], &links, join)),
            column_at(first)..column_at(visible_end),
            omitted,
        );
    };
    // Keep the open row as a range in the original glyph buffer. In particular,
    // CJK characters each break independently without allocating a vector per token.
    let mut start = 0;
    let mut end = 0;
    let mut used = 0;
    // A continuation can join the previous row with or without a dropped space.
    let mut join = None;
    let mut styled_row = false;
    for token in glyphs.chunk_by(|a, b| !a.cjk && !b.cjk && a.whitespace == b.whitespace) {
        let offset = end;
        end += token.len();
        let whitespace = token[0].whitespace && !token[0].cjk;
        let columns = token.iter().map(|g| g.width).sum::<usize>();
        if columns > width && !whitespace {
            if start != offset || styled_row {
                let previous = &glyphs[start..offset];
                emit(start, offset, join);
                join = Some(previous.last().is_some_and(|glyph| glyph.whitespace));
            }
            styled_row = false;
            start = offset;
            used = 0;
            // A long word breaks only between complete graphemes. Leave its
            // final piece open so the next token can still fit on that row.
            for (index, glyph) in token.iter().enumerate() {
                if used + glyph.width > width {
                    let split = offset + index;
                    emit(start, split, join);
                    start = split;
                    join = Some(false);
                    used = 0;
                }
                used += glyph.width;
            }
        } else if used > 0 && used + columns > width {
            let previous = &glyphs[start..offset];
            emit(start, offset, join);
            if whitespace {
                // A dropped space still carries the active style, which can
                // leave an empty styled row before an oversized word.
                styled_row = token
                    .iter()
                    .any(|g| g.link.is_some() || emits_style(g.style));
                join = Some(true);
                start = end;
                used = 0;
            } else {
                join = Some(previous.last().is_some_and(|glyph| glyph.whitespace));
                start = offset;
                used = columns;
            }
        } else {
            used += columns;
        }
    }
    if start != end || styled_row {
        emit(start, end, join);
    }
}

/// Whether `style` carries a colour or modifier a row's text would paint.
///
/// A `Reset` colour carried no escape sequence, so it left the style in force alone.
fn emits_style(style: Style) -> bool {
    matches!(style.fg, Some(Color::Indexed(_) | Color::Rgb(..)))
        || matches!(style.bg, Some(Color::Indexed(_) | Color::Rgb(..)))
        || style.add_modifier != Modifier::empty()
}

/// Split the logical line once, retaining the OSC 8 boundaries for each label.
fn glyphs_of<'a>(line: &'a Line<'_>) -> (Vec<Glyph<'a>>, Vec<Link<'a>>) {
    let mut glyphs = Vec::new();
    let mut links = Vec::new();
    let mut column = 0;
    for span in &line.spans {
        let style = line.style.patch(span.style);
        let content = span.content.as_ref();
        let (text, link) = if let Some((open, label, close)) = link_cell(content) {
            let index = links.len();
            links.push((open, close));
            (label, Some(index))
        } else {
            (content, None)
        };
        for text in text.graphemes(true) {
            let width = grapheme_width(text);
            glyphs.push(Glyph {
                column,
                text,
                style,
                width,
                whitespace: text.chars().all(char::is_whitespace),
                cjk: crate::is_cjk_break_grapheme(text),
                link,
            });
            column += width;
        }
    }
    (glyphs, links)
}

/// Most rows fit unchanged. Stop measuring an oversized row as soon as
/// it needs wrapping, especially when the open streaming tail is long.
fn fitted_width(line: &Line<'_>, width: usize) -> Option<usize> {
    let mut remaining = width;
    for span in &line.spans {
        let content = span.content.as_ref();
        let text = link_cell(content).map_or(content, |(_, label, _)| label);
        remaining = remaining_columns(text, remaining)?;
    }
    Some(width - remaining)
}

/// The columns left after a run of text without escape sequences.
/// An overflowing run returns `None` as soon as the first excess glyph is found.
pub(super) fn remaining_columns(text: &str, mut remaining: usize) -> Option<usize> {
    if text.bytes().all(|byte| (0x20..0x7f).contains(&byte)) {
        return remaining.checked_sub(text.len());
    }
    for grapheme in text.graphemes(true) {
        remaining = remaining.checked_sub(grapheme_width(grapheme))?;
    }
    Some(remaining)
}

/// The open sequence, label and close sequence when `content` is exactly one hyperlink cell.
fn link_cell(content: &str) -> Option<(&str, &str, &str)> {
    let open_len = terminal_escape_sequence_len(content)?;
    let (open, rest) = content.split_at_checked(open_len)?;
    if !matches!(parse_osc8_sequence(open), Some(Some(_))) {
        return None;
    }
    let (label, close, tail) = link_parts(rest)?;
    tail.is_empty().then_some((open, label, close))
}

/// Paint each style or hyperlink run as one span.
fn row_line(glyphs: &[Glyph<'_>], links: &[Link<'_>], join: Option<bool>) -> Line<'static> {
    let mut spans = Vec::new();
    if let Some(space) = join {
        spans.push(wrap_marker(space));
    }
    for run in glyphs.chunk_by(|a, b| a.link == b.link && a.style == b.style) {
        let first = &run[0];
        let (open, close) = first.link.map(|index| links[index]).unwrap_or_default();
        let length = run.iter().map(|glyph| glyph.text.len()).sum::<usize>();
        let mut text = String::with_capacity(open.len() + length + close.len());
        text.push_str(open);
        for glyph in run {
            text.push_str(glyph.text);
        }
        text.push_str(close);
        spans.push(span(first.style, text));
    }
    line(spans)
}

/// Splits an ANSI-styled string into one `Line` per newline, mapping SGR/OSC8 to span styles.
///
/// The SGR state carries across the newlines: a styled segment can wrap a line break, the way the
/// pickers and the login panel style their header together with the separator newline before it.
///
/// The frozen oracle compares cells, so its ingest fills the colours a sequence never set with
/// `Color::Reset`; the transcript path leaves them unset and patches its row colour over them.
#[cfg(test)]
pub(crate) fn from_ansi(text: &str) -> Vec<Line<'static>> {
    let mut sgr = SgrState::default();
    text.split('\n')
        .map(|row| {
            let mut line = line_from_ansi(row, &mut sgr);
            for span in &mut line.spans {
                span.style.fg = span.style.fg.or(Some(Color::Reset));
                span.style.bg = span.style.bg.or(Some(Color::Reset));
            }
            line
        })
        .collect()
}

/// One terminal row with the styles its escape sequences asked for, over `base`.
///
/// `base` is the colour the row would have with no sequence at all, so a child that colours
/// nothing keeps the card's own token and a child that colours a diff shows its red and green.
/// The style lands on the spans rather than on the line: a card frames its rows by copying their
/// spans, and a line style would not survive that.
pub(crate) fn ansi_line(text: &str, base: Style) -> Line<'static> {
    let mut sgr = SgrState::default();
    patch_row(line_from_ansi(text, &mut sgr), base)
}

/// `line` with `base` filling every style field its spans leave unset.
///
/// `Style::patch` lets its argument win, so the row's own colours stay on top of the base.
pub(crate) fn patch_row(mut line: Line<'static>, base: Style) -> Line<'static> {
    for span in &mut line.spans {
        span.style = base.patch(span.style);
    }
    line
}

/// `text` split at every newline, with each row's escape sequences applied.
///
/// A row that ends in a carriage return came from a CRLF pair, so the carriage return is dropped
/// rather than painted as the row's last cell.
pub(crate) fn ansi_rows(text: &str, base: Style) -> Vec<Line<'static>> {
    text.split('\n')
        .map(|row| ansi_line(row.strip_suffix('\r').unwrap_or(row), base))
        .collect()
}

/// The styled equivalent of `wrap_text`: the same rows, carried as spans.
///
/// `wrap_text` already leaves every row self-contained (styles carried onto continuation lines,
/// links closed and reopened, the trailing reset on the last row), so wrapping keeps a single
/// implementation and the rows only have to be ingested here. The trailing reset is zero-width, so
/// ingesting it drops no cell.
#[cfg(test)] // The ANSI wrapper the frozen oracle copies still wrap with.
pub(crate) fn wrap_ansi(text: &str, width: usize) -> Vec<Line<'static>> {
    // No wrapped row holds a newline, so the ingest returns exactly one line per row.
    from_ansi(&wrap_text(text, width).join("\n"))
}

/// Serializes lines back to an ANSI string, one line per newline. Spans must not contain
/// newlines.
///
/// Only the frozen ANSI oracles still serialize rows: the production pipeline carries lines.
#[cfg(test)]
pub(crate) fn to_ansi(lines: &[Line<'static>]) -> String {
    let mut out = String::new();
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        for span in &line.spans {
            let prefix = super::ansi::style_prefix(line.style.patch(span.style));
            if prefix.is_empty() {
                out.push_str(&span.content);
            } else {
                out.push_str(&prefix);
                out.push_str(&span.content);
                out.push_str("\x1b[0m");
            }
        }
    }
    out
}

fn has_osc8_close(mut rest: &str) -> bool {
    while !rest.is_empty() {
        if let Some(len) = sequence_len(rest) {
            let (sequence, tail) = rest.split_at(len);
            if matches!(parse_osc8_sequence(sequence), Some(None)) {
                return true;
            }
            rest = tail;
            continue;
        }
        let next = rest.graphemes(true).next().map_or(1, str::len);
        rest = &rest[next..];
    }
    false
}

/// The spans of one terminal row: SGR sequences style the runs, OSC 8 sequences open links, and
/// every other sequence is zero-width.
fn line_from_ansi(text: &str, sgr: &mut SgrState) -> Line<'static> {
    let mut spans = Vec::new();
    let mut run = String::new();
    let mut run_style = sgr.patch();
    let mut open_link: Option<String> = None;
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(len) = sequence_len(rest) {
            let (sequence, tail) = rest.split_at(len);
            rest = tail;
            match parse_osc8_sequence(sequence) {
                // Keep each styled run inside a closed hyperlink self-contained so SGR
                // sequences inside OSC 8 (as emitted by the frozen ANSI oracle) keep both
                // their style and their hyperlink cell.
                Some(Some(_)) => {
                    push_run(&mut spans, &mut run, run_style, open_link.as_deref());
                    open_link = has_osc8_close(rest).then(|| sequence.to_owned());
                }
                // A closing sequence ends an open link or carries no text on its own.
                Some(None) => {
                    push_run(&mut spans, &mut run, run_style, open_link.as_deref());
                    open_link = None;
                }
                None => {
                    if let Some(params) = sgr_params(sequence) {
                        sgr.apply(params);
                    }
                    // Any other sequence is zero-width and carries no text either.
                }
            }
            continue;
        }
        // An escape that opens no complete sequence is a chunk boundary, not text: drop what the
        // unfinished sequence left behind instead of painting its parameter bytes.
        if rest.starts_with('\x1b') {
            rest = &rest[unterminated_len(rest)..];
            continue;
        }

        let grapheme = rest
            .graphemes(true)
            .next()
            .expect("a non-empty string has a grapheme");
        let Some(tail) = rest.strip_prefix(grapheme) else {
            break;
        };
        rest = tail;
        // A tab paints the three columns the layout math gives it as unstyled blanks.
        if grapheme == "\t" {
            push_run(&mut spans, &mut run, run_style, open_link.as_deref());
            spans.push(span(
                crate::theme::style(None, None),
                " ".repeat(grapheme_width(grapheme)),
            ));
            continue;
        }
        let current_style = sgr.patch();
        if run.is_empty() {
            run_style = current_style;
        } else if current_style != run_style {
            push_run(&mut spans, &mut run, run_style, open_link.as_deref());
            run_style = current_style;
        }
        // A control character has no cell of its own: it becomes the replacement mark the other
        // display paths use, so a caller can still see that something was there.
        if grapheme.chars().any(char::is_control) {
            run.push(char::REPLACEMENT_CHARACTER);
        } else {
            run.push_str(grapheme);
        }
    }
    push_run(&mut spans, &mut run, run_style, open_link.as_deref());
    line(spans)
}

fn push_run(
    spans: &mut Vec<Span<'static>>,
    run: &mut String,
    style: Style,
    open_link: Option<&str>,
) {
    if !run.is_empty() {
        let text = std::mem::take(run);
        let content = match open_link {
            Some(open) => format!("{open}{text}\x1b]8;;\x1b\\"),
            None => text,
        };
        spans.push(span(style, content));
    }
}

/// The rows of unstyled text, one per newline, ready for a carried style to be folded in.
pub(crate) fn raw_rows(text: &str) -> Vec<Line<'static>> {
    text.split('\n')
        .map(|row| line(vec![Span::raw(row.to_owned())]))
        .collect()
}

/// Whether `line` carries no text, which is how a row list encodes a newline.
pub(crate) fn is_blank_row(line: &Line<'_>) -> bool {
    line.spans.iter().all(|span| span.content.is_empty())
}

/// Appends `rows` to `content`, continuing `content`'s last row while it has no newline.
///
/// A row list carries the newline structure of the text it came from: no rows is empty text, and a
/// blank trailing row stands for the text's trailing newline.
pub(crate) fn append_rows(content: &mut Vec<Line<'static>>, rows: &[Line<'static>]) {
    let Some((first, rest)) = rows.split_first() else {
        return;
    };
    let closed_row = content.last().is_none_or(is_blank_row);
    if closed_row {
        content.extend_from_slice(rows);
        return;
    }
    let spans = first
        .spans
        .iter()
        .map(|span| Span::styled(span.content.clone(), first.style.patch(span.style)));
    content
        .last_mut()
        .expect("the open row is present")
        .spans
        .extend(spans);
    content.extend_from_slice(rest);
}

/// Display width of `line` in terminal columns.
pub(crate) fn line_width(line: &Line<'_>) -> usize {
    line.spans
        .iter()
        .map(|span| crate::display_width(&span.content))
        .sum()
}

/// Appends styled spaces until `line` is exactly `width` columns wide.
///
/// The padding takes the style of the last span because the ANSI builders pad
/// inside the styled segment, so a background set there covers the padding too.
pub(crate) fn pad(line: Line<'static>, width: u16) -> Line<'static> {
    let width = usize::from(width);
    let used = line_width(&line);
    let Line {
        style,
        mut spans,
        alignment,
    } = line;
    if used < width {
        let padding_style = spans
            .last()
            .map_or_else(|| crate::theme::style(None, None), |span| span.style);
        spans.push(Span::styled(" ".repeat(width - used), padding_style));
    }
    Line {
        style,
        spans,
        alignment,
    }
}

/// Adds the output margins to a transcript row. A message or tool background extends through
/// both margins, while a normal row leaves them at the terminal background.
pub(crate) fn pad_output_row(line: &mut Line<'static>, padding: usize, width: usize) {
    if padding > 0 {
        line.spans.insert(0, Span::raw(" ".repeat(padding)));
    }
    if line.style.bg.is_some() {
        let fill = width.saturating_sub(line_width(line));
        if fill > 0 {
            line.spans.push(Span::raw(" ".repeat(fill)));
        }
    }
}

/// Extends one row of a user message into the full-width `userMessageBg` band.
///
/// The band is the message's background, so it fills the cells a span leaves to the terminal
/// default as well as the padding after the text; a span that sets a background of its own keeps
/// it. The padding takes the band style because the last span may have closed the band with a
/// reset, unlike [`pad`], whose ANSI builders padded inside the styled segment.
pub(crate) fn user_message_band_row(line: Line<'static>, width: u16) -> Line<'static> {
    let band = crate::theme::bg("userMessageBg");
    let used = line_width(&line);
    let Line {
        style,
        mut spans,
        alignment,
    } = line;
    for span in &mut spans {
        if matches!(span.style.bg, None | Some(Color::Reset)) {
            span.style.bg = band.bg;
        }
    }
    let width = usize::from(width);
    if used < width {
        spans.push(Span::styled(" ".repeat(width - used), band));
    }
    Line {
        style: style.patch(band),
        spans,
        alignment,
    }
}

/// `text` clipped to `width` columns, dropping a grapheme that does not fit.
///
/// The ANSI truncation helpers appended a style reset to what they returned,
/// which a span would paint as literal text, so plain text is clipped here instead.
pub(crate) fn clip_text(text: &str, width: usize) -> String {
    clip_graphemes(text, width).0
}

/// Whether an SGR parameter list resets all active attributes (`\x1b[m` or `\x1b[0m`).
fn is_sgr_reset(params: &str) -> bool {
    params.is_empty() || params.split(';').all(|part| part.is_empty() || part == "0")
}

/// The kept prefix of `text`, the columns it uses, and whether a grapheme had
/// to be dropped.
///
/// Zero-width CSI SGR and OSC 8 hyperlink sequences are passed through without
/// consuming display columns. When clipping truncates inside an open OSC 8 link
/// or active SGR sequence, closing sequences are appended so truncated titles
/// (such as tool card borders) never leak sliced escape bytes or unclosed state.
fn clip_graphemes(text: &str, width: usize) -> (String, usize, bool) {
    let mut kept = String::new();
    let mut used = 0;
    let mut rest = text;
    let mut in_osc8 = false;
    let mut in_sgr = false;
    // Escape sequences seen after the last emitted grapheme wait until another
    // grapheme fits, so truncation before a link's label never emits an empty link.
    let mut pending_seq = String::new();
    let mut pending_osc8 = false;
    let mut pending_sgr = false;

    while !rest.is_empty() {
        if let Some(seq_len) = terminal_escape_sequence_len(rest) {
            let (sequence, tail) = rest.split_at(seq_len);
            rest = tail;
            match parse_osc8_sequence(sequence) {
                Some(Some(_)) => {
                    pending_seq.push_str(sequence);
                    pending_osc8 = true;
                }
                Some(None) => {
                    if pending_seq.is_empty() && in_osc8 {
                        kept.push_str(sequence);
                        in_osc8 = false;
                        pending_osc8 = false;
                    } else {
                        pending_seq.push_str(sequence);
                        pending_osc8 = false;
                    }
                }
                None => {
                    if let Some(params) = sgr_params(sequence) {
                        if is_sgr_reset(params) {
                            if pending_seq.is_empty() && in_sgr {
                                kept.push_str(sequence);
                                in_sgr = false;
                                pending_sgr = false;
                            } else {
                                pending_seq.push_str(sequence);
                                pending_sgr = false;
                            }
                        } else {
                            pending_seq.push_str(sequence);
                            pending_sgr = true;
                        }
                    } else if pending_seq.is_empty() {
                        kept.push_str(sequence);
                    } else {
                        pending_seq.push_str(sequence);
                    }
                }
            }
            continue;
        }

        let Some(grapheme) = rest.graphemes(true).next() else {
            break;
        };
        rest = &rest[grapheme.len()..];
        let grapheme_width = crate::grapheme_width(grapheme);
        if used + grapheme_width > width {
            if in_osc8 {
                kept.push_str("\x1b]8;;\x1b\\");
            }
            if in_sgr {
                kept.push_str("\x1b[0m");
            }
            return (kept, used, true);
        }
        if !pending_seq.is_empty() {
            kept.push_str(&pending_seq);
            pending_seq.clear();
            in_osc8 = pending_osc8;
            in_sgr = pending_sgr;
        }
        kept.push_str(grapheme);
        used += grapheme_width;
    }

    if !pending_seq.is_empty() {
        kept.push_str(&pending_seq);
    }
    (kept, used, false)
}

/// Truncates `line` at `width` columns.
///
/// A grapheme that does not fit is dropped instead of being split across the
/// edge, matching how `paint_text_line` stops at the last column it can fill.
pub(crate) fn clip(line: Line<'static>, width: u16) -> Line<'static> {
    let width = usize::from(width);
    if line_width(&line) <= width {
        return line;
    }
    let Line {
        style,
        spans,
        alignment,
    } = line;
    let mut remaining = width;
    let mut clipped = Vec::new();
    'spans: for span in spans {
        if remaining == 0 {
            break;
        }
        let (kept, used, overflowed) = clip_graphemes(&span.content, remaining);
        remaining -= used;
        if !kept.is_empty() {
            clipped.push(Span::styled(kept, span.style));
        }
        if overflowed {
            break 'spans;
        }
    }
    Line {
        style,
        spans: clipped,
        alignment,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::widgets::{equivalence::assert_same_lines, init_test_theme};

    fn text_of(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn pad_fills_the_row_to_the_requested_width() {
        init_test_theme();
        let padded = pad(line(vec![span(crate::theme::fg("text"), "abc")]), 5);

        assert_eq!(line_width(&padded), 5);
        assert_eq!(text_of(&padded), "abc  ");
    }

    #[test]
    fn clip_drops_a_wide_grapheme_that_does_not_fit() {
        let clipped = clip(line(vec![plain("日本語")]), 5);

        assert_eq!(text_of(&clipped), "日本");
        assert_eq!(line_width(&clipped), 4);
    }

    #[test]
    fn clip_stops_between_spans_and_keeps_zero_width_graphemes() {
        init_test_theme();
        let clipped = clip(
            line(vec![
                plain("ab"),
                span(crate::theme::fg("accent"), "cd\u{200b}ef"),
            ]),
            4,
        );

        assert_eq!(text_of(&clipped), "abcd\u{200b}");
        assert_eq!(line_width(&clipped), 4);
    }

    #[test]
    fn clip_closes_long_file_osc8_hyperlink_for_ascii_and_cjk_labels() {
        init_test_theme();
        let ascii_link = "\x1b]8;;file:///workspace/crates/vanora/src/tui/src/widgets/text.rs\x1b\\crates/vanora/src/tui/src/widgets/text.rs\x1b]8;;\x1b\\";
        let clipped = clip(line(vec![plain("read "), plain(ascii_link)]), 15);
        assert_eq!(line_width(&clipped), 15);
        assert_eq!(
            text_of(&clipped),
            "read \x1b]8;;file:///workspace/crates/vanora/src/tui/src/widgets/text.rs\x1b\\crates/van\x1b]8;;\x1b\\"
        );

        // BEL-terminated OSC 8 links also close cleanly when truncated.
        let bel_link =
            "\x1b]8;;file:///workspace/notes.txt\x07very/long/path/notes.txt\x1b]8;;\x07";
        assert_eq!(
            clip_text(bel_link, 9),
            "\x1b]8;;file:///workspace/notes.txt\x07very/long\x1b]8;;\x1b\\"
        );

        // Double-width CJK labels drop the overflowing grapheme and still emit a closing OSC 8.
        let cjk_link = "\x1b]8;;file:///workspace/%E6%97%A5%E6%9C%AC%E8%AA%9E.rs\x1b\\日本語ファイル.rs\x1b]8;;\x1b\\";
        let clipped_cjk = clip(line(vec![plain("edit "), plain(cjk_link)]), 10);
        assert_eq!(line_width(&clipped_cjk), 9);
        assert_eq!(
            text_of(&clipped_cjk),
            "edit \x1b]8;;file:///workspace/%E6%97%A5%E6%9C%AC%E8%AA%9E.rs\x1b\\日本\x1b]8;;\x1b\\"
        );

        // Active SGR + OSC 8 sequences close both when truncated, and drop unopened links when zero
        // columns remain for the label.
        let styled_link = "\x1b[36m\x1b]8;;file:///workspace/a.rs\x1b\\abcdef\x1b]8;;\x1b\\\x1b[0m";
        assert_eq!(
            clip_text(styled_link, 3),
            "\x1b[36m\x1b]8;;file:///workspace/a.rs\x1b\\abc\x1b]8;;\x1b\\\x1b[0m"
        );
        assert_eq!(clip_text(cjk_link, 1), "");
    }

    fn text_of_line(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn thinking_label_is_italic_in_the_thinking_colour() {
        init_test_theme();
        let label = thinking_label();

        assert_eq!(text_of_line(&label), "✻ Thinking…");
        assert_eq!(label.spans[0].style.fg, crate::theme::fg("thinkingText").fg);
        assert_eq!(label.spans[1].style.fg, crate::theme::fg("thinkingText").fg);
        assert!(label.spans[1].style.add_modifier.contains(Modifier::ITALIC));
        assert!(
            label.spans.iter().all(|span| is_decoration(span.style)),
            "the label is a control, so a selection skips it"
        );
        assert_eq!(copy_all(&[label]), "", "a copy leaves the label's row out");
    }

    /// Rows a wrapped line has to match: word breaks, dropped wrap spaces, CJK, tabs, long words,
    /// hyperlinks, carried styles and trailing whitespace.
    fn wrap_corpus() -> Vec<Line<'static>> {
        let link = "\x1b]8;;https://example.com\x1b\\click here\x1b]8;;\x1b\\";
        let long_link =
            "\x1b]8;;https://example.com/very/long\x1b\\averylonglinklabel\x1b]8;;\x1b\\";
        vec![
            line(vec![span(
                crate::theme::fg("text"),
                "alpha beta gamma delta",
            )]),
            line(vec![span(crate::theme::fg("accent"), "hello world")]),
            line(vec![plain("日本語の文章です")]),
            line(vec![plain("a\tb c")]),
            line(vec![span(crate::theme::fg("dim"), "0123456789abcdef")]),
            line(vec![plain("trailing space   ")]),
            line(vec![span(
                crate::theme::style(Some("text"), Some("toolPendingBg")),
                "banded run of words",
            )]),
            line(vec![span(
                Style::new().add_modifier(Modifier::ITALIC),
                "italic words here",
            )]),
            line(vec![
                plain("before "),
                span(Style::new(), link),
                plain(" after"),
            ]),
            line(vec![span(Style::new(), long_link)]),
            line(vec![plain("日本語 abc 日本")]),
            line(vec![
                plain("宽字符 e\u{301} "),
                span(crate::theme::fg("accent"), "👩‍💻开发"),
                plain("　继续"),
            ]),
            line(Vec::new()),
        ]
    }

    #[test]
    fn wrap_lines_keeps_the_rows_the_ansi_wrapper_built() {
        init_test_theme();
        let lines = wrap_corpus();
        for width in [1usize, 2, 3, 5, 6, 8, 10, 16, 24, 40] {
            let wrapped = wrap_lines(&lines, width);
            let expected = wrap_ansi(&to_ansi(&lines), width);
            assert_same_lines(
                "wrap_lines against wrap_ansi",
                &wrapped,
                &expected,
                width.min(60) as u16,
            );
        }
    }

    #[test]
    fn wrap_lines_drops_the_space_it_wraps_at() {
        init_test_theme();
        let source = line(vec![plain("alpha beta gamma")]);
        let wrapped = wrap_lines(std::slice::from_ref(&source), 10);

        assert_eq!(
            wrapped.iter().map(text_of).collect::<Vec<_>>(),
            ["alpha beta", "gamma"]
        );
    }

    #[test]
    fn wrap_lines_reopens_a_hyperlink_on_every_row() {
        let link = "\x1b]8;;https://example.com\x1b\\click here\x1b]8;;\x1b\\";
        let source = line(vec![span(Style::new(), link)]);
        let wrapped = wrap_lines(std::slice::from_ref(&source), 6);

        assert_eq!(wrapped.len(), 2);
        for row in &wrapped {
            let spans = row
                .spans
                .iter()
                .filter(|span| !span.content.is_empty())
                .collect::<Vec<_>>();
            assert_eq!(spans.len(), 1, "the label piece stays one link cell");
            assert!(spans[0].content.starts_with("\x1b]8;;https://example.com"));
            assert!(spans[0].content.ends_with("\x1b]8;;\x1b\\"));
        }
    }

    /// The text a selection over every row of `lines` copies.
    fn copy_all(lines: &[Line<'static>]) -> String {
        let rows = lines.iter().map(copy_row_text).collect::<Vec<_>>();
        copied_text(rows.iter().map(|row| (row.as_str(), row.clone())))
    }

    #[test]
    fn the_copy_marker_takes_one_column_and_the_join_markers_none() {
        assert_eq!(grapheme_width(&COPY_DECORATION.to_string()), 1);
        for marker in [COPY_FRAME_ROW, COPY_JOIN, COPY_JOIN_SPACE] {
            assert_eq!(grapheme_width(&marker.to_string()), 0, "{marker:?}");
        }
    }

    #[test]
    fn a_soft_wrapped_line_copies_as_one_line() {
        init_test_theme();
        let source = line(vec![plain("alpha beta gamma delta")]);
        let wrapped = wrap_lines(std::slice::from_ref(&source), 11);
        assert_eq!(wrapped.len(), 2);
        assert_eq!(copy_all(&wrapped), "alpha beta gamma delta");

        let word = line(vec![plain("abcdefghij")]);
        let broken = wrap_lines(std::slice::from_ref(&word), 4);
        assert_eq!(broken.len(), 3);
        assert_eq!(
            copy_all(&broken),
            "abcdefghij",
            "a broken word joins without a space"
        );

        let two = vec![line(vec![plain("one")]), line(vec![plain("two")])];
        assert_eq!(
            copy_all(&wrap_lines(&two, 40)),
            "one\ntwo",
            "real line breaks stay"
        );
    }

    #[test]
    fn a_framed_box_copies_its_title_and_text_without_the_frame() {
        init_test_theme();
        let body = vec![
            line(vec![plain(
                "first line of output that is long enough to wrap",
            )]),
            line(Vec::new()),
            line(vec![plain("last")]),
        ];
        let rows = framed_box(
            vec![plain("$ cargo test")],
            &body,
            Some(span(crate::theme::fg("dim"), "Took 1.2s")),
            crate::theme::fg("border"),
            None,
            24,
        );
        assert_eq!(
            copy_all(&rows[..rows.len() - 1]),
            "$ cargo test\nfirst line of output that is long enough to wrap\n\nlast",
            "no corner, rail, fill or bottom border, and the wrapped row joins again"
        );
        assert!(
            rows[1]
                .spans
                .first()
                .is_some_and(|span| is_decoration(span.style)),
            "the rail is a frame glyph"
        );
    }

    #[test]
    fn the_selection_highlight_leaves_frame_glyphs_alone() {
        init_test_theme();
        let row = line(vec![
            span(decoration(crate::theme::fg("border")), "│ "),
            plain("text"),
            span(decoration(crate::theme::fg("border")), " │"),
        ]);
        let highlighted = crate::highlight_selection_columns(row, 0, 7);
        for span in &highlighted.spans {
            let selected = span.style.bg == crate::theme::selection_style().bg
                && span.style.add_modifier == crate::theme::selection_style().add_modifier;
            assert_eq!(
                selected,
                !is_decoration(span.style),
                "{:?} is highlighted only when it is text",
                span.content
            );
        }
    }
}
