//! Paints one styled ANSI row string into ratatui buffer cells.
//!
//! The TUI still builds every row as an ANSI string (`theme::foreground`,
//! markdown rendering, ...). This module turns such a string into cells so
//! ratatui's buffer diff can do the terminal work, without changing layout:
//! the same graphemes land in the same columns.

use std::num::NonZeroU16;

use ratatui::{
    buffer::{Buffer, Cell, CellDiffOption},
    style::{Color, Modifier, Style},
};
use unicode_segmentation::UnicodeSegmentation;

use crate::{display_width, grapheme_width, parse_osc8_sequence, terminal_escape_sequence_len};

/// Paints `text` into `row`, clipped to the buffer width, blanking the rest of
/// the row so cells from a wider previous row cannot survive.
pub(crate) fn paint_row(buffer: &mut Buffer, row: u16, text: &str) {
    let area = buffer.area;
    if row >= area.height {
        return;
    }
    for column in 0..area.width {
        if let Some(cell) = cell_mut(buffer, row, column) {
            cell.reset();
        }
    }

    let mut sgr = SgrState::default();
    let mut column = 0u16;
    let mut rest = text;
    while !rest.is_empty() && column < area.width {
        if let Some(len) = terminal_escape_sequence_len(rest) {
            let (sequence, tail) = rest.split_at(len);
            rest = tail;
            match parse_osc8_sequence(sequence) {
                // A hyperlink is squeezed into one cell so the terminal applies the
                // escape sequence with the link text and ratatui knows its width.
                Some(Some(_)) => {
                    let Some((label, close, tail)) = link_parts(rest) else {
                        break;
                    };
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
                        cell.set_style(sgr.style());
                    }
                    column = column.saturating_add(width);
                }
                // A closing sequence without an open link carries no text.
                Some(None) => {}
                None => {
                    if let Some(params) = sgr_params(sequence) {
                        sgr.apply(params);
                    }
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
            cell.set_style(sgr.style());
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
}

/// Splits the label, the closing sequence and the remaining text of a link.
fn link_parts(text: &str) -> Option<(&str, &str, &str)> {
    let mut cursor = 0;
    while cursor < text.len() {
        let (label, rest) = text.split_at(cursor);
        if let Some(len) = terminal_escape_sequence_len(rest) {
            let (sequence, tail) = rest.split_at(len);
            if matches!(parse_osc8_sequence(sequence), Some(None)) {
                return Some((label, sequence, tail));
            }
            cursor += len;
            continue;
        }
        cursor += rest.graphemes(true).next()?.len();
    }
    None
}

fn cell_mut(buffer: &mut Buffer, row: u16, column: u16) -> Option<&mut Cell> {
    let area = buffer.area;
    if row >= area.height || column >= area.width {
        return None;
    }
    buffer.cell_mut((area.x.saturating_add(column), area.y.saturating_add(row)))
}

/// The `\x1b[...m` parameters, or `None` for any other escape sequence.
fn sgr_params(sequence: &str) -> Option<&str> {
    let params = sequence.strip_prefix("\x1b[")?;
    params.strip_suffix('m')
}

#[derive(Clone, Copy, Default)]
struct SgrState {
    fg: Option<Color>,
    bg: Option<Color>,
    modifiers: Modifier,
}

impl SgrState {
    fn style(self) -> Style {
        Style::new()
            .fg(self.fg.unwrap_or(Color::Reset))
            .bg(self.bg.unwrap_or(Color::Reset))
            .add_modifier(self.modifiers)
    }

    fn apply(&mut self, params: &str) {
        let mut codes = Vec::new();
        for part in params.split(';') {
            if part.is_empty() {
                codes.push(0);
                continue;
            }
            let Ok(code) = part.parse::<u16>() else {
                return;
            };
            codes.push(code);
        }
        if codes.is_empty() {
            codes.push(0);
        }

        let mut index = 0;
        while index < codes.len() {
            let code = codes[index];
            index += 1;
            let target_fg = match code {
                0 => {
                    *self = Self::default();
                    continue;
                }
                1 => {
                    self.modifiers.insert(Modifier::BOLD);
                    continue;
                }
                2 => {
                    self.modifiers.insert(Modifier::DIM);
                    continue;
                }
                3 => {
                    self.modifiers.insert(Modifier::ITALIC);
                    continue;
                }
                4 => {
                    self.modifiers.insert(Modifier::UNDERLINED);
                    continue;
                }
                5 => {
                    self.modifiers.insert(Modifier::SLOW_BLINK);
                    continue;
                }
                7 => {
                    self.modifiers.insert(Modifier::REVERSED);
                    continue;
                }
                8 => {
                    self.modifiers.insert(Modifier::HIDDEN);
                    continue;
                }
                9 => {
                    self.modifiers.insert(Modifier::CROSSED_OUT);
                    continue;
                }
                22 => {
                    self.modifiers.remove(Modifier::BOLD | Modifier::DIM);
                    continue;
                }
                23 => {
                    self.modifiers.remove(Modifier::ITALIC);
                    continue;
                }
                24 => {
                    self.modifiers.remove(Modifier::UNDERLINED);
                    continue;
                }
                25 => {
                    self.modifiers.remove(Modifier::SLOW_BLINK);
                    continue;
                }
                27 => {
                    self.modifiers.remove(Modifier::REVERSED);
                    continue;
                }
                28 => {
                    self.modifiers.remove(Modifier::HIDDEN);
                    continue;
                }
                29 => {
                    self.modifiers.remove(Modifier::CROSSED_OUT);
                    continue;
                }
                30..=37 => {
                    self.fg = Some(Color::Indexed((code - 30) as u8));
                    continue;
                }
                39 => {
                    self.fg = None;
                    continue;
                }
                40..=47 => {
                    self.bg = Some(Color::Indexed((code - 40) as u8));
                    continue;
                }
                49 => {
                    self.bg = None;
                    continue;
                }
                90..=97 => {
                    self.fg = Some(Color::Indexed((code - 90 + 8) as u8));
                    continue;
                }
                100..=107 => {
                    self.bg = Some(Color::Indexed((code - 100 + 8) as u8));
                    continue;
                }
                38 | 48 => code == 38,
                _ => continue,
            };

            let color = match codes.get(index).copied() {
                Some(5) => {
                    let value = codes.get(index + 1).copied();
                    match value {
                        Some(value) => {
                            index += 2;
                            Some(Color::Indexed(value as u8))
                        }
                        None => None,
                    }
                }
                Some(2) => match (
                    codes.get(index + 1).copied(),
                    codes.get(index + 2).copied(),
                    codes.get(index + 3).copied(),
                ) {
                    (Some(red), Some(green), Some(blue)) => {
                        index += 4;
                        Some(Color::Rgb(red as u8, green as u8, blue as u8))
                    }
                    _ => None,
                },
                _ => None,
            };
            match color {
                Some(color) if target_fg => self.fg = Some(color),
                Some(color) => self.bg = Some(color),
                // An incomplete color specification ends the sequence.
                None => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use ratatui::layout::Rect;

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
}
