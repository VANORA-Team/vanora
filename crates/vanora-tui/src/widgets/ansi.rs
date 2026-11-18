//! ANSI parsing for the hyperlink cells and the frozen oracle copies.
//!
//! `text::wrap_lines` reads a hyperlink cell back out of a span, and the oracle copies of the ANSI
//! painter ingest whole rows with the SGR table below, so one escape parameter means the same style
//! on either path.

use ratatui::style::{Color, Modifier, Style};
use unicode_segmentation::UnicodeSegmentation;

use crate::{parse_osc8_sequence, terminal_escape_sequence_len};

/// The `\x1b[...m` parameters, or `None` for any other escape sequence.
pub(crate) fn sgr_params(sequence: &str) -> Option<&str> {
    let params = sequence.strip_prefix("\x1b[")?;
    params.strip_suffix('m')
}

/// Splits the label, the closing sequence and the remaining text of a link.
pub(crate) fn link_parts(text: &str) -> Option<(&str, &str, &str)> {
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

/// SGR prefix that reproduces `style` from the default state, or an empty string when `style`
/// carries nothing. Used by the temporary `Line` → ANSI bridge.
#[cfg(test)] // Only the frozen ANSI oracle copies serialize rows with it.
pub(crate) fn style_prefix(style: Style) -> String {
    let mut params = Vec::new();
    match style.fg {
        Some(Color::Indexed(index)) => params.push(format!("38;5;{index}")),
        Some(Color::Rgb(red, green, blue)) => params.push(format!("38;2;{red};{green};{blue}")),
        _ => {}
    }
    match style.bg {
        Some(Color::Indexed(index)) => params.push(format!("48;5;{index}")),
        Some(Color::Rgb(red, green, blue)) => params.push(format!("48;2;{red};{green};{blue}")),
        _ => {}
    }
    for (flag, code) in [
        (Modifier::BOLD, 1),
        (Modifier::DIM, 2),
        (Modifier::ITALIC, 3),
        (Modifier::UNDERLINED, 4),
        (Modifier::SLOW_BLINK, 5),
        (Modifier::RAPID_BLINK, 6),
        (Modifier::REVERSED, 7),
        (Modifier::HIDDEN, 8),
        (Modifier::CROSSED_OUT, 9),
    ] {
        if style.add_modifier.contains(flag) {
            params.push(code.to_string());
        }
    }
    if params.is_empty() {
        String::new()
    } else {
        format!("\x1b[{}m", params.join(";"))
    }
}

/// The style carried by the SGR sequences read so far.
#[derive(Clone, Copy, Default)]
pub(crate) struct SgrState {
    fg: Option<Color>,
    bg: Option<Color>,
    modifiers: Modifier,
}

impl SgrState {
    pub(crate) fn style(self) -> Style {
        Style::new()
            .fg(self.fg.unwrap_or(Color::Reset))
            .bg(self.bg.unwrap_or(Color::Reset))
            .add_modifier(self.modifiers)
    }

    pub(crate) fn apply(&mut self, params: &str) {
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
    use super::*;

    #[test]
    fn sgr_state_maps_colors_and_modifiers_to_a_style() {
        let mut state = SgrState::default();
        assert_eq!(
            state.style(),
            Style::new().fg(Color::Reset).bg(Color::Reset)
        );

        state.apply("1;31;48;2;1;2;3");
        assert_eq!(
            state.style(),
            Style::new()
                .fg(Color::Indexed(1))
                .bg(Color::Rgb(1, 2, 3))
                .add_modifier(Modifier::BOLD)
        );

        state.apply("0");
        assert_eq!(
            state.style(),
            Style::new().fg(Color::Reset).bg(Color::Reset)
        );
    }

    #[test]
    fn sgr_params_only_accepts_color_sequences() {
        assert_eq!(sgr_params("\x1b[1;4m"), Some("1;4"));
        assert_eq!(sgr_params("\x1b[2K"), None);
        assert_eq!(sgr_params("\x1b]8;;x\x1b\\"), None);
    }

    #[test]
    fn link_parts_splits_the_label_and_the_closing_sequence() {
        let text = "click\x1b]8;;\x1b\\!";
        assert_eq!(link_parts(text), Some(("click", "\x1b]8;;\x1b\\", "!")));
        assert_eq!(link_parts("no link here"), None);
    }
}
