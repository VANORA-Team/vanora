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
    fn padding_clears_cells_that_held_a_wider_previous_row() {
        let mut buffer = empty_buffer(6, 1);
        paint_row(&mut buffer, 0, "日本語");
        assert_eq!(buffer[(0, 0)].symbol(), "日");
        assert_eq!(buffer[(4, 0)].symbol(), "語");
        paint_row(&mut buffer, 0, "ab");
        assert_eq!(row_symbols(&buffer, 0), ["a", "b", " ", " ", " ", " "]);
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
}
