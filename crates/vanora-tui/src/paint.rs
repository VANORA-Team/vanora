//! Paints styled rows into ratatui buffer cells.
//!
//! The TUI still builds most rows as ANSI strings (`theme::foreground`,
//! markdown rendering, ...) and some as ratatui lines (the chrome rows, the
//! transcript). Both are turned into cells here so ratatui's buffer diff can do
//! the terminal work, without changing layout: the same graphemes land in the
//! same columns, whichever path produced the row.

use std::num::NonZeroU16;

use ratatui::{
    buffer::{Buffer, Cell, CellDiffOption},
    style::Style,
    text::Line,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    display_width, grapheme_width, parse_osc8_sequence, terminal_escape_sequence_len,
    widgets::ansi::{SgrState, link_parts, sgr_params},
};

/// Paints `text` into `row`, clipped to the buffer width, blanking the rest of
/// the row so cells from a wider previous row cannot survive.
pub(crate) fn paint_row(buffer: &mut Buffer, row: u16, text: &str) {
    let area = buffer.area;
    if row >= area.height {
        return;
    }
    blank_row(buffer, row);

    let mut sgr = SgrState::default();
    let mut column = 0u16;
    // The SGR sequences split the row into runs that share one style; each run is
    // written with the style in force where it starts.
    let mut run_start = 0usize;
    let mut cursor = 0usize;
    while cursor < text.len() && column < area.width {
        let rest = text.get(cursor..).unwrap_or_default();
        let Some(len) = terminal_escape_sequence_len(rest) else {
            let grapheme = rest
                .graphemes(true)
                .next()
                .expect("a non-empty string has a grapheme");
            cursor += grapheme.len();
            continue;
        };
        let Some((sequence, _)) = rest.split_at_checked(len) else {
            break;
        };
        if let Some(params) = sgr_params(sequence) {
            column = write_run(
                buffer,
                row,
                column,
                text.get(run_start..cursor).unwrap_or_default(),
                sgr.style(),
            );
            sgr.apply(params);
            run_start = cursor + len;
        }
        cursor += len;
    }
    write_run(
        buffer,
        row,
        column,
        text.get(run_start..).unwrap_or_default(),
        sgr.style(),
    );
}

/// Paints `line` into `row` the same way `paint_row` paints an ANSI row.
pub(crate) fn paint_text_line(buffer: &mut Buffer, row: u16, line: &Line<'_>) {
    let area = buffer.area;
    if row >= area.height {
        return;
    }
    blank_row(buffer, row);

    let mut column = 0u16;
    for span in &line.spans {
        if column >= area.width {
            return;
        }
        let style = line.style.patch(span.style);
        column = write_run(buffer, row, column, &span.content, style);
    }
}

/// Writes one grapheme into one cell, leaving the rest of the row alone.
///
/// The caller owns the row layout: this only clears the cells the symbol
/// replaces, so a row already painted by [`paint_row`] or [`paint_text_line`]
/// keeps its text.
pub(crate) fn paint_cell(buffer: &mut Buffer, row: u16, column: u16, symbol: &str, style: Style) {
    if let Some(cell) = cell_mut(buffer, row, column) {
        cell.reset();
        cell.set_symbol(symbol);
        cell.set_style(style);
    }
}

fn blank_row(buffer: &mut Buffer, row: u16) {
    for column in 0..buffer.area.width {
        if let Some(cell) = cell_mut(buffer, row, column) {
            cell.reset();
        }
    }
}

/// Paints one style-homogeneous run of `text` from `column` on and returns the next free column.
///
/// The run may still carry zero-width escape sequences: an OSC 8 hyperlink is squeezed into one
/// cell so the terminal applies the escape sequence with the link text and ratatui knows its
/// width, and any other sequence is skipped. Paint stops at the buffer edge, so a wide grapheme is
/// dropped rather than split.
fn write_run(buffer: &mut Buffer, row: u16, column: u16, text: &str, style: Style) -> u16 {
    let area = buffer.area;
    let mut column = column;
    let mut rest = text;
    while !rest.is_empty() && column < area.width {
        if let Some(len) = terminal_escape_sequence_len(rest) {
            let (sequence, tail) = rest.split_at(len);
            rest = tail;
            // A closing sequence without an open link carries no text, and so does an open link
            // that never closes: without a label boundary the sequence is only zero-width.
            if let Some(Some(_)) = parse_osc8_sequence(sequence)
                && let Some((label, close, tail)) = link_parts(rest)
            {
                let Ok(width) = u16::try_from(display_width(label)) else {
                    break;
                };
                if width == 0 {
                    // An empty label carries nothing to render.
                    rest = tail;
                    continue;
                }
                if column.saturating_add(width) > area.width {
                    // The link does not fit: paint the label as plain text and let
                    // the grapheme path clip it, so the row keeps its prefix.
                    rest = label;
                    continue;
                }
                rest = tail;
                if let Some(cell) = cell_mut(buffer, row, column)
                    && let Some(forced) = NonZeroU16::new(width)
                {
                    cell.reset();
                    cell.set_symbol(&format!("{sequence}{label}{close}"));
                    cell.set_diff_option(CellDiffOption::ForcedWidth(forced));
                    cell.set_style(style);
                }
                column = column.saturating_add(width);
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
        let width = grapheme_width(grapheme);
        if width == 0 {
            continue;
        }
        let Ok(width) = u16::try_from(width) else {
            break;
        };
        if column.saturating_add(width) > area.width {
            break;
        }
        // A tab is measured as three columns by the layout math, so paint the
        // columns it occupies as blanks instead of relying on tab stops.
        if grapheme == "\t" {
            column = column.saturating_add(width);
            continue;
        }
        if let Some(cell) = cell_mut(buffer, row, column) {
            cell.reset();
            cell.set_symbol(grapheme);
            cell.set_style(style);
        }
        let mut covered = 1u16;
        while covered < width {
            if let Some(cell) = cell_mut(buffer, row, column.saturating_add(covered)) {
                cell.reset();
            }
            covered += 1;
        }
        column = column.saturating_add(width);
    }
    column
}

fn cell_mut(buffer: &mut Buffer, row: u16, column: u16) -> Option<&mut Cell> {
    let area = buffer.area;
    if row >= area.height || column >= area.width {
        return None;
    }
    buffer.cell_mut((area.x.saturating_add(column), area.y.saturating_add(row)))
}

#[cfg(test)]
mod tests {
    use ratatui::{
        layout::Rect,
        style::{Color, Modifier},
        text::Span,
    };

    use super::*;

    fn empty_buffer(width: u16, height: u16) -> Buffer {
        Buffer::empty(Rect::new(0, 0, width, height))
    }

    fn row_symbols(buffer: &Buffer, row: u16) -> Vec<String> {
        (0..buffer.area.width)
            .map(|column| {
                buffer
                    .cell((column, row))
                    .expect("row and column are inside the buffer")
                    .symbol()
                    .to_owned()
            })
            .collect()
    }

    #[test]
    fn plain_row_paints_the_whole_width_and_leaves_the_buffer_alone() {
        let mut buffer = empty_buffer(10, 2);
        paint_row(&mut buffer, 0, "hello");
        assert_eq!(
            row_symbols(&buffer, 0),
            ["h", "e", "l", "l", "o", " ", " ", " ", " ", " "]
        );
        assert_eq!(row_symbols(&buffer, 1), [" "; 10]);
    }

    #[test]
    fn sgr_color_applies_to_one_cell_and_reset_restores_the_default() {
        let mut buffer = empty_buffer(3, 1);
        paint_row(&mut buffer, 0, "\x1b[31mx\x1b[0m");
        assert_eq!(buffer[(0, 0)].symbol(), "x");
        assert_eq!(buffer[(0, 0)].fg, Color::Indexed(1));
        assert_eq!(buffer[(1, 0)].fg, Color::Reset);
        assert_eq!(buffer[(2, 0)].fg, Color::Reset);
    }

    #[test]
    fn sgr_extended_colors_and_modifiers_map_to_the_matching_style() {
        let mut buffer = empty_buffer(1, 1);
        paint_row(&mut buffer, 0, "\x1b[38;5;196mx");
        assert_eq!(buffer[(0, 0)].fg, Color::Indexed(196));

        paint_row(&mut buffer, 0, "\x1b[48;2;1;2;3mx");
        assert_eq!(buffer[(0, 0)].bg, Color::Rgb(1, 2, 3));

        paint_row(&mut buffer, 0, "\x1b[1;2;3;4;7;9mx");
        assert_eq!(
            buffer[(0, 0)].modifier,
            Modifier::BOLD
                | Modifier::DIM
                | Modifier::ITALIC
                | Modifier::UNDERLINED
                | Modifier::REVERSED
                | Modifier::CROSSED_OUT
        );

        let mut buffer = empty_buffer(3, 1);
        paint_row(&mut buffer, 0, "\x1b[1;4mab\x1b[22;24mc");
        assert_eq!(
            buffer[(0, 0)].modifier,
            Modifier::BOLD | Modifier::UNDERLINED
        );
        assert_eq!(
            buffer[(1, 0)].modifier,
            Modifier::BOLD | Modifier::UNDERLINED
        );
        assert_eq!(buffer[(2, 0)].modifier, Modifier::empty());
    }

    #[test]
    fn wide_grapheme_occupies_two_cells_with_one_symbol() {
        let mut buffer = empty_buffer(4, 1);
        paint_row(&mut buffer, 0, "日x");
        assert_eq!(buffer[(0, 0)].symbol(), "日");
        assert_eq!(buffer[(1, 0)].symbol(), " ");
        assert_eq!(buffer[(2, 0)].symbol(), "x");
        assert_eq!(buffer[(3, 0)].symbol(), " ");
    }

    #[test]
    fn text_longer_than_the_width_is_clipped_to_the_row() {
        let mut buffer = empty_buffer(5, 2);
        paint_row(&mut buffer, 0, "abcdefgh");
        assert_eq!(row_symbols(&buffer, 0), ["a", "b", "c", "d", "e"]);
        assert_eq!(row_symbols(&buffer, 1), [" "; 5]);
    }

    #[test]
    fn padding_clears_cells_that_held_a_wider_previous_row() {
        let mut buffer = empty_buffer(6, 1);
        paint_row(&mut buffer, 0, "日本語");
        assert_eq!(buffer[(0, 0)].symbol(), "日");
        assert_eq!(buffer[(4, 0)].symbol(), "語");
        paint_row(&mut buffer, 0, "ab");
        assert_eq!(row_symbols(&buffer, 0), ["a", "b", " ", " ", " ", " "]);
    }

    #[test]
    fn a_hyperlink_renders_as_one_cell_and_the_diff_is_clean() {
        let mut first = empty_buffer(8, 1);
        let mut second = empty_buffer(8, 1);
        let row = "\x1b]8;;https://example.com\x1b\\click\x1b]8;;\x1b\\!";
        paint_row(&mut first, 0, row);
        paint_row(&mut second, 0, row);
        assert_eq!(
            first[(0, 0)].symbol(),
            "\x1b]8;;https://example.com\x1b\\click\x1b]8;;\x1b\\"
        );
        assert_eq!(first[(5, 0)].symbol(), "!");
        assert!(first.diff(&second).is_empty());
    }

    #[test]
    fn hyperlink_that_does_not_fit_paints_its_label_prefix() {
        let mut buffer = empty_buffer(4, 1);
        paint_row(
            &mut buffer,
            0,
            "\x1b]8;;https://example.com\x1b\\abcdef\x1b]8;;\x1b\\",
        );
        assert_eq!(row_symbols(&buffer, 0), ["a", "b", "c", "d"]);
    }

    #[test]
    fn painting_the_same_row_into_fresh_buffers_yields_identical_cells() {
        let row = "\x1b[38;5;6m╭· Session 1 ×╮\x1b[0m";
        let mut first = empty_buffer(20, 3);
        let mut second = empty_buffer(20, 3);
        paint_row(&mut first, 1, row);
        paint_row(&mut second, 1, row);
        assert!(first.diff(&second).is_empty());
    }

    #[test]
    fn a_text_line_paints_the_cells_its_ansi_row_paints() {
        for row in [
            "\x1b[38;5;6m╭· Session 1 ×╮\x1b[0m",
            "\x1b]8;;https://example.com\x1b\\click\x1b]8;;\x1b\\!",
            "a\tb",
            "日本語x",
            "\x1b[1;4mbold underline\x1b[0m",
            "\x1b[48;2;1;2;3mbackground\x1b[0m rest",
        ] {
            let mut ansi_buffer = empty_buffer(24, 1);
            paint_row(&mut ansi_buffer, 0, row);
            let mut line_buffer = empty_buffer(24, 1);
            let lines = crate::widgets::text::from_ansi(row);
            paint_text_line(&mut line_buffer, 0, &lines[0]);

            assert!(
                ansi_buffer.diff(&line_buffer).is_empty(),
                "{row:?} paints different cells as a line than as an ANSI row"
            );
            assert_eq!(
                ansi_buffer[(0, 0)].diff_option,
                line_buffer[(0, 0)].diff_option,
                "{row:?} lost the forced cell width"
            );
        }
    }

    #[test]
    fn a_text_line_blanks_the_rest_of_the_row() {
        let mut buffer = empty_buffer(6, 1);
        paint_row(&mut buffer, 0, "日本語");
        let line = Line::from(vec![Span::raw("ab")]);

        paint_text_line(&mut buffer, 0, &line);

        assert_eq!(row_symbols(&buffer, 0), ["a", "b", " ", " ", " ", " "]);
    }

    #[test]
    fn a_text_line_applies_the_line_style_under_the_span_style() {
        let line = Line::from(vec![Span::styled("x", Style::new().bg(Color::Indexed(4)))])
            .style(Style::new().fg(Color::Indexed(2)));
        let mut buffer = empty_buffer(2, 1);

        paint_text_line(&mut buffer, 0, &line);

        assert_eq!(buffer[(0, 0)].fg, Color::Indexed(2));
        assert_eq!(buffer[(0, 0)].bg, Color::Indexed(4));
    }
}
