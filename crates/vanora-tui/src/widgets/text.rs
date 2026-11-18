//! Helpers for building ratatui lines from styled spans.

use std::borrow::Cow;

use ratatui::{
    style::Style,
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation;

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

    #[test]
    fn clip_to_zero_columns_produces_an_empty_row() {
        let clipped = clip(line(vec![plain("abc")]), 0);

        assert!(clipped.spans.is_empty());
        assert_eq!(line_width(&clipped), 0);
    }
}
