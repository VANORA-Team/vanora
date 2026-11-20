//! The transcript scrollbar: one column of track cells with a proportional thumb.
//!
//! Pi draws the transcript scrollbar only while the rows overflow the viewport
//! and sizes the thumb to the share of the rows that is visible.

use std::ops::Range;

use ratatui::buffer::Buffer;

use crate::{paint, preferences::ScrollbarMode, theme};

/// The track glyph pi draws under the thumb.
const TRACK_GLYPH: &str = "│";
/// The thumb glyph: a full block, so the thumb color alone draws the bar.
const THUMB_GLYPH: &str = "█";

/// The transcript column the scrollbar occupies, or `None` when the wrapped rows reach the area
/// edge.
///
/// The transcript wraps to `area_width - 2 * padding` and paints `padding` leading blanks, so the
/// right-most column is blank exactly when the output padding is non-zero. The scrollbar uses that
/// margin instead of reserving a column from the wrap width: reserving one would change the layout
/// of a transcript that fits, and wrapping twice to learn whether it overflows would rebuild the
/// width-keyed render cache on every frame.
pub(crate) fn transcript_column(area_width: u16, padding: usize) -> Option<u16> {
    (padding > 0).then(|| area_width.saturating_sub(1))
}

/// The rows of a `viewport_rows`-tall track covered by the thumb, or `None` when `total_rows` fit
/// the viewport and no track is drawn at all.
///
/// The thumb covers at least one row and never more than the track, and its offset follows
/// `first_visible_row` proportionally, so the first transcript row puts it at the top of the track.
fn thumb_rows(
    viewport_rows: usize,
    total_rows: usize,
    first_visible_row: usize,
) -> Option<Range<usize>> {
    if viewport_rows == 0 || total_rows <= viewport_rows {
        return None;
    }
    let size = (viewport_rows * viewport_rows / total_rows).clamp(1, viewport_rows);
    let travel = viewport_rows - size;
    let max_offset = total_rows - viewport_rows;
    let start = (first_visible_row.min(max_offset) * travel + max_offset / 2) / max_offset;
    Some(start..start + size)
}

/// Whether `mode` draws a scrollbar for a window of `viewport_rows` rows over `total_rows`.
///
/// The transcript reports this with the track's cells so a press on the margin only grabs the
/// scrollbar the frame really drew.
pub(crate) fn draws_track(mode: ScrollbarMode, viewport_rows: usize, total_rows: usize) -> bool {
    if viewport_rows == 0 {
        return false;
    }
    match mode {
        ScrollbarMode::Auto => total_rows > viewport_rows,
        ScrollbarMode::Always => true,
        ScrollbarMode::Hidden => false,
    }
}

/// Paints the track and its thumb into `column` from `first_row` down according to `mode`.
pub(crate) fn paint(
    buffer: &mut Buffer,
    first_row: usize,
    column: u16,
    viewport_rows: usize,
    total_rows: usize,
    first_visible_row: usize,
    mode: ScrollbarMode,
) {
    if !draws_track(mode, viewport_rows, total_rows) {
        return;
    }
    let thumb =
        thumb_rows(viewport_rows, total_rows, first_visible_row).unwrap_or(0..viewport_rows);
    let track_style = theme::fg("scrollbarTrack");
    let thumb_style = theme::fg("scrollbarThumb");
    for local in 0..viewport_rows {
        let Ok(row) = u16::try_from(first_row.saturating_add(local)) else {
            break;
        };
        let (glyph, style) = if thumb.contains(&local) {
            (THUMB_GLYPH, thumb_style)
        } else {
            (TRACK_GLYPH, track_style)
        };
        paint::paint_cell(buffer, row, column, glyph, style);
    }
}

#[cfg(test)]
mod tests {
    use ratatui::{buffer::Buffer, layout::Rect, style::Color};

    use super::*;
    use crate::widgets::init_test_theme;

    fn token_color(token: &str) -> Color {
        theme::color(token).unwrap_or(Color::Reset)
    }

    fn column_symbols(buffer: &Buffer, column: u16) -> String {
        (0..buffer.area.height)
            .map(|row| buffer[(column, row)].symbol())
            .collect()
    }

    #[test]
    fn the_scrollbar_takes_the_right_margin_the_output_padding_leaves_blank() {
        assert_eq!(transcript_column(80, 1), Some(79));
        assert_eq!(transcript_column(80, 0), None);
        assert_eq!(transcript_column(0, 1), Some(0));
    }

    #[test]
    fn the_thumb_is_proportional_and_never_shorter_than_one_row() {
        assert_eq!(thumb_rows(0, 5, 0), None);
        assert_eq!(thumb_rows(10, 10, 0), None);
        assert_eq!(thumb_rows(10, 4, 0), None);

        assert_eq!(thumb_rows(10, 15, 0), Some(0..6));
        assert_eq!(thumb_rows(10, 15, 2), Some(2..8));
        assert_eq!(thumb_rows(10, 15, 5), Some(4..10));

        assert_eq!(thumb_rows(10, 100, 0), Some(0..1));
        assert_eq!(thumb_rows(10, 100, 45), Some(5..6));
        assert_eq!(thumb_rows(10, 100, 90), Some(9..10));
    }

    #[test]
    fn a_thumb_offset_past_the_end_stays_at_the_bottom_of_the_track() {
        let unbounded = thumb_rows(10, 100, usize::MAX);
        assert_eq!(unbounded, Some(9..10));
        assert_eq!(thumb_rows(10, 100, 90), unbounded);
    }

    #[test]
    fn the_track_and_thumb_fill_one_column_and_leave_the_neighbours_alone() {
        init_test_theme();
        let mut buffer = Buffer::empty(Rect::new(0, 0, 6, 4));
        buffer.set_string(0, 0, "xxxxx", ratatui::style::Style::default());

        paint(&mut buffer, 0, 5, 4, 20, 0, ScrollbarMode::Auto);

        assert_eq!(column_symbols(&buffer, 5), "█│││");
        assert_eq!(buffer[(4, 0)].symbol(), "x");
    }

    #[test]
    fn the_thumb_and_the_track_use_the_scrollbar_color_tokens() {
        init_test_theme();
        let mut buffer = Buffer::empty(Rect::new(0, 0, 1, 5));

        paint(&mut buffer, 0, 0, 5, 20, 0, ScrollbarMode::Auto);

        assert_eq!(buffer[(0, 0)].fg, token_color("scrollbarThumb"));
        for row in 1..5 {
            assert_eq!(buffer[(0, row)].fg, token_color("scrollbarTrack"));
        }
    }

    #[test]
    fn rows_that_fit_paint_nothing() {
        init_test_theme();
        let mut buffer = Buffer::empty(Rect::new(0, 0, 1, 5));

        paint(&mut buffer, 0, 0, 5, 5, 0, ScrollbarMode::Auto);

        assert_eq!(column_symbols(&buffer, 0), "     ");
    }

    #[test]
    fn always_mode_keeps_the_track_when_the_rows_fit() {
        init_test_theme();
        let mut buffer = Buffer::empty(Rect::new(0, 0, 1, 5));

        paint(&mut buffer, 0, 0, 5, 5, 0, ScrollbarMode::Always);

        assert_eq!(column_symbols(&buffer, 0), "█████");
    }

    #[test]
    fn only_a_mode_that_draws_a_track_reports_one() {
        assert!(draws_track(ScrollbarMode::Auto, 5, 20));
        assert!(!draws_track(ScrollbarMode::Auto, 5, 5));
        assert!(draws_track(ScrollbarMode::Always, 5, 5));
        assert!(!draws_track(ScrollbarMode::Hidden, 5, 20));
        assert!(
            !draws_track(ScrollbarMode::Auto, 0, 20),
            "no rows, no track"
        );
    }

    #[test]
    fn hidden_mode_paints_nothing_even_when_the_rows_overflow() {
        init_test_theme();
        let mut buffer = Buffer::empty(Rect::new(0, 0, 1, 5));

        paint(&mut buffer, 0, 0, 5, 20, 0, ScrollbarMode::Hidden);

        assert_eq!(column_symbols(&buffer, 0), "     ");
    }
}
