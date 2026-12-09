//! Shared row painter and the frozen ANSI oracle.

pub(crate) use vanora_tui_sdk::paint::{paint_cell, paint_text_line, prepend_cell_prefix};

#[cfg(test)]
use {
    crate::tui::{
        parse_osc8_sequence, terminal_escape_sequence_len,
        widgets::ansi::{SgrState, sgr_params},
    },
    ratatui::buffer::Buffer,
    unicode_segmentation::UnicodeSegmentation,
    vanora_tui_sdk::paint::{blank_row, write_run},
};

#[cfg(test)]
fn has_osc8_close(mut rest: &str) -> bool {
    while !rest.is_empty() {
        if let Some(len) = terminal_escape_sequence_len(rest) {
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

/// Paints `text` into `row`, clipped to the buffer width, blanking the rest of
/// the row so cells from a wider previous row cannot survive.
///
/// Only the frozen ANSI oracles still paint rows from strings.
#[cfg(test)]
pub(crate) fn paint_row(buffer: &mut Buffer, row: u16, text: &str) {
    let area = buffer.area;
    if row >= area.height {
        return;
    }
    blank_row(buffer, row);

    let mut sgr = SgrState::default();
    let mut column = 0u16;
    let mut open_link: Option<String> = None;
    let mut run = String::new();
    let mut run_style = sgr.style();
    let flush = |buffer: &mut Buffer,
                 column: u16,
                 run: &mut String,
                 style: ratatui::style::Style,
                 open_link: Option<&str>| {
        if run.is_empty() {
            return column;
        }
        let segment = std::mem::take(run);
        match open_link {
            Some(open) => {
                let wrapped = format!("{open}{segment}\x1b]8;;\x1b\\");
                write_run(buffer, row, column, &wrapped, style)
            }
            None => write_run(buffer, row, column, &segment, style),
        }
    };
    let mut cursor = 0usize;
    while cursor < text.len() && column < area.width {
        let rest = text.get(cursor..).unwrap_or_default();
        if let Some(len) = terminal_escape_sequence_len(rest) {
            let Some((sequence, tail)) = rest.split_at_checked(len) else {
                break;
            };
            if let Some(target) = parse_osc8_sequence(sequence) {
                column = flush(buffer, column, &mut run, run_style, open_link.as_deref());
                open_link = target.and_then(|_| has_osc8_close(tail).then(|| sequence.to_owned()));
            } else if let Some(params) = sgr_params(sequence) {
                sgr.apply(params);
            }
            cursor += len;
            continue;
        }
        let grapheme = rest
            .graphemes(true)
            .next()
            .expect("a non-empty string has a grapheme");
        let current_style = sgr.style();
        if run.is_empty() {
            run_style = current_style;
        } else if current_style != run_style {
            column = flush(buffer, column, &mut run, run_style, open_link.as_deref());
            run_style = current_style;
        }
        run.push_str(grapheme);
        cursor += grapheme.len();
    }
    flush(buffer, column, &mut run, run_style, open_link.as_deref());
}

#[cfg(test)]
mod tests {
    use ratatui::{
        layout::Rect,
        style::{Color, Modifier, Style},
        text::{Line, Span},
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

    const ZONE_START: &str = "\x1b]133;A\x07";
    const ZONE_END: &str = "\x1b]133;B\x07\x1b]133;C\x07";

    fn cell_width(buffer: &Buffer, row: u16, column: u16) -> u16 {
        use ratatui::buffer::CellWidth;
        buffer[(column, row)].cell_width()
    }

    fn plain_hello() -> Buffer {
        let mut buffer = empty_buffer(8, 1);
        paint_text_line(&mut buffer, 0, &Line::from("hello"));
        buffer
    }

    #[test]
    fn a_zone_prefix_rides_on_the_first_cell_without_moving_the_row() {
        let plain = plain_hello();
        let mut marked = plain_hello();

        prepend_cell_prefix(&mut marked, 0, 0, ZONE_START);

        assert_eq!(marked[(0, 0)].symbol(), format!("{ZONE_START}h"));
        assert_eq!(cell_width(&marked, 0, 0), 1, "the prefix writes no column");
        assert_eq!(
            row_symbols(&plain, 0),
            ["h", "e", "l", "l", "o", " ", " ", " "]
        );
        assert_eq!(row_symbols(&marked, 0)[1..], row_symbols(&plain, 0)[1..]);
        let diff = plain.diff(&marked);
        assert_eq!(diff.len(), 1, "only the prefixed cell is a repaint");
        assert_eq!((diff[0].0, diff[0].1), (0, 0));
    }

    #[test]
    fn a_zone_prefix_keeps_a_wide_grapheme_two_columns_wide() {
        let mut buffer = empty_buffer(4, 1);
        paint_text_line(&mut buffer, 0, &Line::from("日x"));

        prepend_cell_prefix(&mut buffer, 0, 0, ZONE_START);

        assert_eq!(buffer[(0, 0)].symbol(), format!("{ZONE_START}日"));
        assert_eq!(
            cell_width(&buffer, 0, 0),
            2,
            "the wide grapheme keeps both columns"
        );
        assert_eq!(buffer[(1, 0)].symbol(), " ");
        assert_eq!(buffer[(2, 0)].symbol(), "x");
    }

    #[test]
    fn a_zone_prefix_keeps_a_link_cell_and_its_label_width() {
        let mut buffer = empty_buffer(8, 1);
        let link = "\x1b]8;;https://example.com\x1b\\click\x1b]8;;\x1b\\";
        paint_row(&mut buffer, 0, &format!("{link}!"));

        prepend_cell_prefix(&mut buffer, 0, 0, ZONE_START);

        assert_eq!(buffer[(0, 0)].symbol(), format!("{ZONE_START}{link}"));
        assert_eq!(cell_width(&buffer, 0, 0), 5, "the label keeps its columns");
        assert_eq!(buffer[(5, 0)].symbol(), "!");
    }

    #[test]
    fn the_same_zone_prefix_does_not_diff_and_a_changed_one_repaints_its_cell() {
        let marked = |prefix: Option<&str>| {
            let mut buffer = plain_hello();
            if let Some(prefix) = prefix {
                prepend_cell_prefix(&mut buffer, 0, 0, prefix);
            }
            buffer
        };

        let first = marked(Some(ZONE_START));
        let second = marked(Some(ZONE_START));
        assert!(
            first.diff(&second).is_empty(),
            "a steady frame repaints nothing"
        );

        let without = marked(None);
        let other = marked(Some(ZONE_END));
        assert_eq!(
            without.diff(&first).len(),
            1,
            "a new marker repaints one cell"
        );
        assert_eq!(
            other.diff(&first).len(),
            1,
            "a changed marker repaints one cell"
        );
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
    fn a_link_that_scrolls_away_repaints_every_column_of_its_label() {
        let link = "\x1b]8;;file:///work/README.md\x1b\\README.md\x1b]8;;\x1b\\";
        let mut with_link = empty_buffer(20, 1);
        paint_text_line(
            &mut with_link,
            0,
            &Line::from(vec![Span::raw("ab "), Span::raw(link)]),
        );
        let mut plain = empty_buffer(20, 1);
        paint_text_line(&mut plain, 0, &Line::from("ab"));

        let repainted = with_link
            .diff(&plain)
            .into_iter()
            .map(|(column, _, _)| column)
            .collect::<Vec<_>>();
        assert_eq!(
            repainted,
            (3..12).collect::<Vec<_>>(),
            "the link cell and the eight cells under the rest of its label are written"
        );
        assert!(
            plain.diff(&with_link).len() == 1,
            "drawing the link writes its one cell"
        );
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
            let lines = crate::tui::widgets::text::from_ansi(row);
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
