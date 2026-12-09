//! The transcript scrollbar: one column of track cells with a proportional thumb.
//!
//! Pi shows the transcript scrollbar only for a moment after the rows scroll, sizes the thumb to
//! the share of the rows that is visible with a two-row floor, and switches the thumb glyph while
//! the pointer drags it.

use std::{
    ops::Range,
    time::{Duration, Instant},
};

use ratatui::buffer::Buffer;

use crate::tui::{paint, preferences::ScrollbarMode, theme};

/// The track glyph pi draws under the thumb.
const TRACK_GLYPH: &str = "│";
/// The idle thumb glyph: a thin bar, so the track stays visible around the thumb.
const THUMB_GLYPH: &str = "┃";
/// The thumb glyph while a drag holds it.
const ACTIVE_THUMB_GLYPH: &str = "█";

/// How long `Auto` keeps the track on screen after the last transcript scroll.
pub(crate) const AUTO_HIDE_DELAY: Duration = Duration::from_secs(1);

/// The transcript column the scrollbar occupies, or `None` when `mode` never draws a track.
///
/// `Always` keeps the right edge even when the output padding leaves it blank, and `Auto` paints
/// over the last content column while it is visible, so neither mode needs a blank margin.
pub(crate) fn transcript_column(area_width: u16, mode: ScrollbarMode) -> Option<u16> {
    if mode == ScrollbarMode::Hidden || area_width == 0 {
        return None;
    }
    Some(area_width - 1)
}

/// The rows of a `viewport_rows`-tall track covered by the thumb, or `None` when `total_rows` fit
/// the viewport and no thumb is needed.
///
/// The thumb covers at least two rows, never more than the track, and its offset follows
/// `first_visible_row` proportionally, so the first transcript row puts it at the top of the track.
pub(crate) fn thumb_rows(
    viewport_rows: usize,
    total_rows: usize,
    first_visible_row: usize,
) -> Option<Range<usize>> {
    if viewport_rows == 0 || total_rows <= viewport_rows {
        return None;
    }
    let min_size = viewport_rows.min(2);
    let size = (viewport_rows * viewport_rows / total_rows).clamp(min_size, viewport_rows);
    let travel = viewport_rows - size;
    let max_offset = total_rows - viewport_rows;
    let start = (first_visible_row.min(max_offset) * travel + max_offset / 2) / max_offset;
    Some(start..start + size)
}

/// Whether `mode` draws a track for a window of `viewport_rows` rows over `total_rows`.
///
/// `Auto` shows the track for [`AUTO_HIDE_DELAY`] after `last_activity` and hides it afterwards,
/// `Always` keeps it while the viewport has rows, and `Hidden` never draws it. An `active` drag or a
/// `hovered` pointer holds an `Auto` track on screen however long it stays there. The caller passes
/// `now` so the delay is testable without a timer.
#[allow(clippy::too_many_arguments)] // Each state that holds the track is a separate input.
pub(crate) fn is_visible(
    mode: ScrollbarMode,
    viewport_rows: usize,
    total_rows: usize,
    now: Instant,
    last_activity: Option<Instant>,
    active: bool,
    hovered: bool,
) -> bool {
    if viewport_rows == 0 {
        return false;
    }
    match mode {
        ScrollbarMode::Auto => {
            total_rows > viewport_rows
                && (active
                    || hovered
                    || last_activity
                        .is_some_and(|last| now.saturating_duration_since(last) < AUTO_HIDE_DELAY))
        }
        ScrollbarMode::Always => true,
        ScrollbarMode::Hidden => false,
    }
}

/// Paints the track and its thumb into `column` from `first_row` down when `visible` is set.
#[allow(clippy::too_many_arguments)] // The track geometry and its two paint flags are all inputs.
pub(crate) fn paint(
    buffer: &mut Buffer,
    first_row: usize,
    column: u16,
    viewport_rows: usize,
    total_rows: usize,
    first_visible_row: usize,
    visible: bool,
    active: bool,
) {
    if !visible {
        return;
    }
    let thumb =
        thumb_rows(viewport_rows, total_rows, first_visible_row).unwrap_or(0..viewport_rows);
    let track_style = theme::fg("scrollbarTrack");
    let thumb_style = theme::fg("scrollbarThumb");
    let thumb_glyph = if active {
        ACTIVE_THUMB_GLYPH
    } else {
        THUMB_GLYPH
    };
    for local in 0..viewport_rows {
        let Ok(row) = u16::try_from(first_row.saturating_add(local)) else {
            break;
        };
        let (glyph, style) = if thumb.contains(&local) {
            (thumb_glyph, thumb_style)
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
    use crate::tui::widgets::init_test_theme;

    fn token_color(token: &str) -> Color {
        theme::color(token).unwrap_or(Color::Reset)
    }

    fn column_symbols(buffer: &Buffer, column: u16) -> String {
        (0..buffer.area.height)
            .map(|row| buffer[(column, row)].symbol())
            .collect()
    }

    #[test]
    fn the_scrollbar_takes_the_right_edge_in_every_mode_that_draws_one() {
        assert_eq!(transcript_column(80, ScrollbarMode::Auto), Some(79));
        assert_eq!(transcript_column(80, ScrollbarMode::Always), Some(79));
        assert_eq!(transcript_column(80, ScrollbarMode::Hidden), None);
        assert_eq!(transcript_column(0, ScrollbarMode::Auto), None);
    }

    #[test]
    fn the_thumb_is_proportional_and_never_shorter_than_two_rows() {
        assert_eq!(thumb_rows(0, 5, 0), None);
        assert_eq!(thumb_rows(10, 10, 0), None);
        assert_eq!(thumb_rows(10, 4, 0), None);

        assert_eq!(thumb_rows(10, 15, 0), Some(0..6));
        assert_eq!(thumb_rows(10, 15, 2), Some(2..8));
        assert_eq!(thumb_rows(10, 15, 5), Some(4..10));

        assert_eq!(thumb_rows(10, 100, 0), Some(0..2));
        assert_eq!(thumb_rows(10, 100, 45), Some(4..6));
        assert_eq!(thumb_rows(10, 100, 90), Some(8..10));
        assert_eq!(
            thumb_rows(1, 100, 0),
            Some(0..1),
            "a one-row track has no room for two"
        );
    }

    #[test]
    fn a_thumb_offset_past_the_end_stays_at_the_bottom_of_the_track() {
        let unbounded = thumb_rows(10, 100, usize::MAX);
        assert_eq!(unbounded, Some(8..10));
        assert_eq!(thumb_rows(10, 100, 90), unbounded);
    }

    #[test]
    fn the_track_and_thumb_fill_one_column_and_leave_the_neighbours_alone() {
        init_test_theme();
        let mut buffer = Buffer::empty(Rect::new(0, 0, 6, 4));
        buffer.set_string(0, 0, "xxxxx", ratatui::style::Style::default());

        paint(&mut buffer, 0, 5, 4, 20, 0, true, false);

        assert_eq!(column_symbols(&buffer, 5), "┃┃││");
        assert_eq!(buffer[(4, 0)].symbol(), "x");
    }

    #[test]
    fn a_dragged_thumb_uses_the_active_glyph() {
        init_test_theme();
        let mut buffer = Buffer::empty(Rect::new(0, 0, 1, 4));

        paint(&mut buffer, 0, 0, 4, 20, 0, true, true);

        assert_eq!(column_symbols(&buffer, 0), "██││");
    }

    #[test]
    fn the_thumb_and_the_track_use_the_scrollbar_color_tokens() {
        init_test_theme();
        let mut buffer = Buffer::empty(Rect::new(0, 0, 1, 5));

        paint(&mut buffer, 0, 0, 5, 20, 0, true, false);

        assert_eq!(buffer[(0, 0)].fg, token_color("scrollbarThumb"));
        assert_eq!(buffer[(0, 1)].fg, token_color("scrollbarThumb"));
        for row in 2..5 {
            assert_eq!(buffer[(0, row)].fg, token_color("scrollbarTrack"));
        }
    }

    #[test]
    fn rows_that_fit_paint_nothing_in_auto_mode() {
        init_test_theme();
        let now = Instant::now();
        let mut buffer = Buffer::empty(Rect::new(0, 0, 1, 5));
        let visible = is_visible(ScrollbarMode::Auto, 5, 5, now, Some(now), false, false);

        paint(&mut buffer, 0, 0, 5, 5, 0, visible, false);

        assert_eq!(column_symbols(&buffer, 0), "     ");
    }

    #[test]
    fn always_mode_keeps_the_track_when_the_rows_fit() {
        init_test_theme();
        let mut buffer = Buffer::empty(Rect::new(0, 0, 1, 5));

        paint(&mut buffer, 0, 0, 5, 5, 0, true, false);

        assert_eq!(column_symbols(&buffer, 0), "┃┃┃┃┃");
    }

    #[test]
    fn auto_appears_with_a_scroll_and_hides_a_second_later() {
        let now = Instant::now();

        assert!(is_visible(
            ScrollbarMode::Auto,
            5,
            20,
            now,
            Some(now),
            false,
            false
        ));
        assert!(is_visible(
            ScrollbarMode::Auto,
            5,
            20,
            now + AUTO_HIDE_DELAY - Duration::from_millis(1),
            Some(now),
            false,
            false
        ));
        assert!(!is_visible(
            ScrollbarMode::Auto,
            5,
            20,
            now + AUTO_HIDE_DELAY,
            Some(now),
            false,
            false
        ));
        assert!(
            !is_visible(ScrollbarMode::Auto, 5, 20, now, None, false, false),
            "nothing scrolled yet, nothing to show"
        );
        assert!(
            !is_visible(ScrollbarMode::Auto, 5, 5, now, Some(now), false, false),
            "rows that fit never show a track"
        );
    }

    #[test]
    fn a_hovered_track_shows_auto_without_a_scroll() {
        let now = Instant::now();

        assert!(
            is_visible(ScrollbarMode::Auto, 5, 20, now, None, false, true),
            "the pointer resting on the track is reason enough to show it"
        );
        assert!(
            !is_visible(ScrollbarMode::Auto, 5, 5, now, None, false, true),
            "rows that fit never show a track, hovered or not"
        );
        assert!(!is_visible(
            ScrollbarMode::Hidden,
            5,
            20,
            now,
            None,
            false,
            true
        ));
    }

    #[test]
    fn leaving_a_hovered_track_falls_back_to_the_hide_delay() {
        let now = Instant::now();

        assert!(
            is_visible(
                ScrollbarMode::Auto,
                5,
                20,
                now + AUTO_HIDE_DELAY * 10,
                None,
                false,
                true
            ),
            "a hovered track stays however stale the last scroll is"
        );
        assert!(is_visible(
            ScrollbarMode::Auto,
            5,
            20,
            now + AUTO_HIDE_DELAY - Duration::from_millis(1),
            Some(now),
            false,
            false
        ));
        assert!(!is_visible(
            ScrollbarMode::Auto,
            5,
            20,
            now + AUTO_HIDE_DELAY,
            Some(now),
            false,
            false
        ));
    }

    #[test]
    fn a_held_drag_keeps_auto_visible_past_the_hide_delay() {
        let now = Instant::now();
        let much_later = now + AUTO_HIDE_DELAY + Duration::from_secs(5);

        assert!(is_visible(
            ScrollbarMode::Auto,
            5,
            20,
            much_later,
            Some(now),
            true,
            false
        ));
        assert!(!is_visible(
            ScrollbarMode::Auto,
            5,
            20,
            much_later,
            Some(now),
            false,
            false
        ));
    }

    #[test]
    fn only_a_mode_that_draws_a_track_reports_one() {
        let now = Instant::now();
        assert!(is_visible(
            ScrollbarMode::Auto,
            5,
            20,
            now,
            Some(now),
            false,
            false
        ));
        assert!(!is_visible(
            ScrollbarMode::Auto,
            5,
            5,
            now,
            Some(now),
            false,
            false
        ));
        assert!(!is_visible(
            ScrollbarMode::Auto,
            5,
            20,
            now,
            None,
            false,
            false
        ));
        assert!(is_visible(
            ScrollbarMode::Always,
            5,
            5,
            now,
            None,
            false,
            false
        ));
        assert!(!is_visible(
            ScrollbarMode::Hidden,
            5,
            20,
            now,
            Some(now),
            false,
            false
        ));
        assert!(
            !is_visible(ScrollbarMode::Auto, 0, 20, now, Some(now), false, false),
            "no rows, no track"
        );
    }

    #[test]
    fn hidden_mode_paints_nothing_even_when_the_rows_overflow() {
        init_test_theme();
        let now = Instant::now();
        let mut buffer = Buffer::empty(Rect::new(0, 0, 1, 5));
        let visible = is_visible(ScrollbarMode::Hidden, 5, 20, now, Some(now), false, false);

        paint(&mut buffer, 0, 0, 5, 20, 0, visible, false);

        assert_eq!(column_symbols(&buffer, 0), "     ");
    }
}
