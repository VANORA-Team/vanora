//! Helpers for building ratatui lines from styled spans.

use std::borrow::Cow;

use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    grapheme_width, parse_osc8_sequence, terminal_escape_sequence_len,
    widgets::ansi::{SgrState, link_parts, sgr_params},
    wrap_text,
};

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

/// The collapsed reasoning run: one italic row in the `thinkingText` colour.
pub(crate) fn thinking_label() -> Line<'static> {
    line(vec![span(
        crate::theme::fg("thinkingText").add_modifier(Modifier::ITALIC),
        "Thinking…",
    )])
}

/// Splits an ANSI-styled string into one `Line` per newline, mapping SGR/OSC8 to span styles.
///
/// The SGR state carries across the newlines: a styled segment can wrap a line break, the way the
/// pickers and the login panel style their header together with the separator newline before it.
pub(crate) fn from_ansi(text: &str) -> Vec<Line<'static>> {
    let mut sgr = SgrState::default();
    text.split('\n')
        .map(|row| line_from_ansi(row, &mut sgr))
        .collect()
}

/// The styled equivalent of `wrap_text`: the same rows, carried as spans.
///
/// `wrap_text` already leaves every row self-contained (styles carried onto continuation lines,
/// links closed and reopened, the trailing reset on the last row), so wrapping keeps a single
/// implementation and the rows only have to be ingested here. The trailing reset is zero-width, so
/// ingesting it drops no cell.
pub(crate) fn wrap_ansi(text: &str, width: usize) -> Vec<Line<'static>> {
    // No wrapped row holds a newline, so the ingest returns exactly one line per row.
    from_ansi(&wrap_text(text, width).join("\n"))
}

/// Serializes lines back to an ANSI string, one line per newline.
///
/// Temporary bridge for the producer conversion slices: their renderers return lines, while the
/// transcript block assembly still concatenates strings. Spans must not contain newlines.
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

fn line_from_ansi(text: &str, sgr: &mut SgrState) -> Line<'static> {
    let mut spans = Vec::new();
    let mut run = String::new();
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(len) = terminal_escape_sequence_len(rest) {
            let (sequence, tail) = rest.split_at(len);
            rest = tail;
            match parse_osc8_sequence(sequence) {
                // A hyperlink is painted as one cell carrying its escape sequence, so the run
                // keeps the whole link in a single span.
                Some(Some(_)) => {
                    if let Some((label, close, tail)) = link_parts(rest) {
                        push_run(&mut spans, &mut run, sgr.style());
                        spans.push(span(sgr.style(), format!("{sequence}{label}{close}")));
                        rest = tail;
                    }
                }
                // A closing sequence without an open link carries no text.
                Some(None) => {}
                None => {
                    if let Some(params) = sgr_params(sequence) {
                        push_run(&mut spans, &mut run, sgr.style());
                        sgr.apply(params);
                    }
                    // Any other sequence is zero-width and carries no text either.
                }
            }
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
            push_run(&mut spans, &mut run, sgr.style());
            spans.push(span(
                crate::theme::style(None, None),
                " ".repeat(grapheme_width(grapheme)),
            ));
            continue;
        }
        run.push_str(grapheme);
    }
    push_run(&mut spans, &mut run, sgr.style());
    line(spans)
}

fn push_run(spans: &mut Vec<Span<'static>>, run: &mut String, style: Style) {
    if !run.is_empty() {
        spans.push(span(style, std::mem::take(run)));
    }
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
        style,
        spans,
        alignment,
    }
}

/// `text` clipped to `width` columns, dropping a grapheme that does not fit.
///
/// The ANSI truncation helpers append a style reset to what they return, which
/// a span would paint as literal text, so plain text is clipped here instead.
pub(crate) fn clip_text(text: &str, width: usize) -> String {
    clip_graphemes(text, width).0
}

/// The kept prefix of `text`, the columns it uses, and whether a grapheme had
/// to be dropped.
fn clip_graphemes(text: &str, width: usize) -> (String, usize, bool) {
    let mut kept = String::new();
    let mut used = 0;
    for grapheme in text.graphemes(true) {
        let grapheme_width = crate::grapheme_width(grapheme);
        if used + grapheme_width > width {
            return (kept, used, true);
        }
        kept.push_str(grapheme);
        used += grapheme_width;
    }
    (kept, used, false)
}

/// Truncates `line` at `width` columns.
///
/// A grapheme that does not fit is dropped instead of being split across the
/// edge, matching how `paint_row` stops at the last column it can fill.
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
    use crate::widgets::init_test_theme;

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
    fn pad_keeps_a_full_row_unchanged() {
        let full = line(vec![plain("abcde")]);

        let padded = pad(full.clone(), 5);

        assert_eq!(text_of(&padded), "abcde");
        assert_eq!(padded.spans.len(), full.spans.len());
    }

    #[test]
    fn pad_styles_the_spaces_like_the_last_span() {
        init_test_theme();
        let background = crate::theme::bg("selectedBg");
        let padded = pad(line(vec![plain("a"), span(background, "b")]), 4);

        assert_eq!(text_of(&padded), "ab  ");
        assert_eq!(padded.spans[2].style, background);
    }

    #[test]
    fn user_message_band_row_fills_the_rest_of_the_row_with_the_band() {
        init_test_theme();
        let padded = user_message_band_row(line(vec![plain("abc")]), 5);

        assert_eq!(line_width(&padded), 5);
        assert_eq!(text_of(&padded), "abc  ");
        assert_eq!(
            padded.spans[1].style.bg,
            crate::theme::bg("userMessageBg").bg
        );
        assert_eq!(
            padded.spans[0].style.bg,
            crate::theme::bg("userMessageBg").bg,
            "the cells a span left to the terminal default take the band"
        );
    }

    #[test]
    fn user_message_band_row_keeps_a_span_background_and_a_kept_foreground() {
        init_test_theme();
        let code = crate::theme::style(Some("accent"), Some("selectedBg"));
        let padded = user_message_band_row(line(vec![span(code, "abc")]), 4);

        assert_eq!(padded.spans[0].style, code);
        assert_eq!(
            padded.spans[1].style.bg,
            crate::theme::bg("userMessageBg").bg
        );
        assert_eq!(
            padded.spans[1].style.fg, None,
            "the padding paints the background only"
        );
    }

    #[test]
    fn clip_drops_a_wide_grapheme_that_does_not_fit() {
        let clipped = clip(line(vec![plain("日本語")]), 5);

        assert_eq!(text_of(&clipped), "日本");
        assert_eq!(line_width(&clipped), 4);
    }

    #[test]
    fn clip_keeps_a_row_that_already_fits() {
        let exact = line(vec![plain("日本語")]);

        let clipped = clip(exact.clone(), 6);

        assert_eq!(text_of(&clipped), "日本語");
        assert_eq!(clipped.spans.len(), exact.spans.len());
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

        assert_eq!(text_of_line(&label), "Thinking…");
        assert_eq!(
            label.spans[0].style,
            crate::theme::fg("thinkingText").add_modifier(Modifier::ITALIC)
        );
    }

    #[test]
    fn from_ansi_splits_rows_and_maps_sgr_to_span_styles() {
        init_test_theme();
        let lines = from_ansi("\x1b[31mred\x1b[0m plain\n\x1b[1;4mbold\x1b[22;24m");

        assert_eq!(lines.len(), 2);
        assert_eq!(text_of_line(&lines[0]), "red plain");
        assert_eq!(
            lines[0].spans[0].style,
            crate::theme::style(None, None).fg(ratatui::style::Color::Indexed(1))
        );
        assert_eq!(lines[0].spans[1].style, crate::theme::style(None, None));
        assert_eq!(text_of_line(&lines[1]), "bold");
        assert_eq!(
            lines[1].spans[0].style,
            crate::theme::style(None, None)
                .add_modifier(ratatui::style::Modifier::BOLD)
                .add_modifier(ratatui::style::Modifier::UNDERLINED)
        );
    }

    #[test]
    fn from_ansi_carries_the_style_across_a_newline() {
        init_test_theme();
        let lines = from_ansi("\x1b[38;5;6m\n── Login ──\n\x1b[0m");

        assert_eq!(lines.len(), 3);
        assert!(lines[0].spans.is_empty(), "the prefix row carries no text");
        assert_eq!(text_of_line(&lines[1]), "── Login ──");
        assert_eq!(
            lines[1].spans[0].style,
            crate::theme::style(None, None).fg(ratatui::style::Color::Indexed(6)),
            "the header keeps the color its prefix set before the newline"
        );
        assert!(lines[2].spans.is_empty(), "the reset closes the segment");
    }

    #[test]
    fn from_ansi_keeps_a_hyperlink_in_one_span() {
        let link = "\x1b]8;;https://example.com\x1b\\click here\x1b]8;;\x1b\\";
        let lines = from_ansi(&format!("a {link} b"));

        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].spans.len(), 3);
        assert_eq!(text_of_line(&lines[0]), format!("a {link} b"));
    }

    #[test]
    fn from_ansi_paints_a_tab_as_three_unstyled_blanks() {
        init_test_theme();
        let lines = from_ansi("\x1b[41mab\tc\x1b[0m");

        assert_eq!(lines[0].spans.len(), 3);
        assert_eq!(text_of_line(&lines[0]), "ab   c");
        assert_eq!(
            lines[0].spans[1].style,
            crate::theme::style(None, None),
            "the tab columns stay unstyled, like the reset cells paint_row leaves there"
        );
    }

    #[test]
    fn wrap_ansi_keeps_one_row_per_wrapped_ansi_row() {
        init_test_theme();
        let wrapped = wrap_ansi("\x1b[31mhello world\x1b[0m", 6);

        assert_eq!(wrapped.len(), 2);
        assert_eq!(text_of_line(&wrapped[0]), "hello");
        assert_eq!(text_of_line(&wrapped[1]), "world");
        assert_eq!(
            wrapped[1].spans[0].style,
            crate::theme::style(None, None).fg(ratatui::style::Color::Indexed(1)),
            "the continuation row carries the style"
        );
    }

    #[test]
    fn clip_to_zero_columns_produces_an_empty_row() {
        let clipped = clip(line(vec![plain("abc")]), 0);

        assert!(clipped.spans.is_empty());
        assert_eq!(line_width(&clipped), 0);
    }

    #[test]
    fn to_ansi_round_trips_through_from_ansi() {
        init_test_theme();
        let lines = vec![
            line(vec![
                plain("plain "),
                span(crate::theme::fg("accent"), "accent"),
            ]),
            line(vec![span(
                crate::theme::style(Some("text"), Some("toolPendingBg")),
                "styled background run",
            )]),
            line(vec![span(
                Style::new()
                    .fg(ratatui::style::Color::Rgb(1, 2, 3))
                    .add_modifier(
                        ratatui::style::Modifier::BOLD | ratatui::style::Modifier::ITALIC,
                    ),
                "rgb bold italic",
            )]),
            line(vec![span(
                crate::theme::style(None, None),
                "日本語 テキスト",
            )]),
            line(Vec::new()),
        ];
        let parsed = from_ansi(&to_ansi(&lines));
        crate::widgets::equivalence::assert_same_lines("round trip", &lines, &parsed, 40);
    }
}
