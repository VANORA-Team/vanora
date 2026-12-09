//! Conversion between 1-based character positions used by tools and the
//! 0-based, encoding-specific positions used on the wire.

use anyhow::{Result, bail};

use crate::runtime::lsp::protocol::Position;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PositionEncoding {
    Utf8,
    Utf16,
    Utf32,
}

impl PositionEncoding {
    pub(crate) fn from_lsp(value: Option<&str>) -> Self {
        match value.unwrap_or("utf-16") {
            "utf-8" => Self::Utf8,
            "utf-32" => Self::Utf32,
            _ => Self::Utf16,
        }
    }

    fn units(self, character: char) -> usize {
        match self {
            Self::Utf8 => character.len_utf8(),
            Self::Utf16 => character.len_utf16(),
            Self::Utf32 => 1,
        }
    }

    /// Convert a 1-based line and 1-based Unicode-character column into a
    /// wire position in this encoding.
    pub(crate) fn encode_position(self, text: &str, line: u32, character: u32) -> Result<Position> {
        let line_index = line
            .checked_sub(1)
            .ok_or_else(|| anyhow::anyhow!("line is 1-based"))? as usize;
        let lines: Vec<&str> = text.split('\n').collect();
        let Some(line_text) = lines.get(line_index) else {
            bail!(
                "line {line} is past the end of the file ({} lines)",
                lines.len()
            );
        };
        let line_text = line_text.strip_suffix('\r').unwrap_or(line_text);
        let character_index = character
            .checked_sub(1)
            .ok_or_else(|| anyhow::anyhow!("character is 1-based"))?
            as usize;
        let characters: Vec<char> = line_text.chars().collect();
        if character_index > characters.len() {
            bail!(
                "character {character} is past the end of line {line} ({} characters)",
                characters.len()
            );
        }
        let units: usize = characters[..character_index]
            .iter()
            .map(|character| self.units(*character))
            .sum();
        Ok(Position {
            line: line - 1,
            character: u32::try_from(units).unwrap_or(u32::MAX),
        })
    }

    /// Convert a wire position into a 1-based line and Unicode-character
    /// column. A position inside a multi-unit character is clamped to that
    /// character's first column.
    pub(crate) fn decode_position(self, text: &str, position: &Position) -> Option<(u32, u32)> {
        let line = text.split('\n').nth(position.line as usize)?;
        let line = line.strip_suffix('\r').unwrap_or(line);
        let target = position.character as usize;
        let mut units = 0usize;
        for (index, character) in line.chars().enumerate() {
            let next = units + self.units(character);
            if target < next {
                return Some((
                    position.line.saturating_add(1),
                    u32::try_from(index).ok()?.saturating_add(1),
                ));
            }
            units = next;
        }
        let characters = u32::try_from(line.chars().count()).ok()?;
        Some((
            position.line.saturating_add(1),
            characters.saturating_add(1),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_positions_are_identity() {
        let text = "let answer = 42;";
        assert_eq!(
            PositionEncoding::Utf16.encode_position(text, 1, 1).unwrap(),
            Position {
                line: 0,
                character: 0
            }
        );
        assert_eq!(
            PositionEncoding::Utf16
                .encode_position(text, 1, 13)
                .unwrap(),
            Position {
                line: 0,
                character: 12
            }
        );
        assert_eq!(
            PositionEncoding::Utf16.decode_position(
                text,
                &Position {
                    line: 0,
                    character: 12
                }
            ),
            Some((1, 13))
        );
    }

    #[test]
    fn counts_unicode_scalars() {
        let text = "// 中文 x";
        assert_eq!(
            PositionEncoding::Utf16.encode_position(text, 1, 5).unwrap(),
            Position {
                line: 0,
                character: 4
            }
        );
        assert_eq!(
            PositionEncoding::Utf16.decode_position(
                text,
                &Position {
                    line: 0,
                    character: 4
                }
            ),
            Some((1, 5))
        );
    }

    #[test]
    fn respects_utf8_utf16_and_utf32_widths() {
        let text = "a😀b";
        let utf16 = PositionEncoding::Utf16.encode_position(text, 1, 3).unwrap();
        assert_eq!(utf16.character, 3);
        let utf8 = PositionEncoding::Utf8.encode_position(text, 1, 3).unwrap();
        assert_eq!(utf8.character, 5);
        let utf32 = PositionEncoding::Utf32.encode_position(text, 1, 3).unwrap();
        assert_eq!(utf32.character, 2);

        let inside_surrogate = Position {
            line: 0,
            character: 2,
        };
        assert_eq!(
            PositionEncoding::Utf16.decode_position(text, &inside_surrogate),
            Some((1, 2))
        );
    }

    #[test]
    fn strips_carriage_returns_for_crlf() {
        let text = "a\r\nbc";
        assert_eq!(
            PositionEncoding::Utf16.encode_position(text, 1, 2).unwrap(),
            Position {
                line: 0,
                character: 1
            }
        );
        assert_eq!(
            PositionEncoding::Utf16.encode_position(text, 2, 2).unwrap(),
            Position {
                line: 1,
                character: 1
            }
        );
    }

    #[test]
    fn accepts_the_position_after_the_last_character() {
        assert_eq!(
            PositionEncoding::Utf16
                .encode_position("abc", 1, 4)
                .unwrap(),
            Position {
                line: 0,
                character: 3
            }
        );
        assert!(
            PositionEncoding::Utf16
                .encode_position("abc", 1, 5)
                .is_err()
        );
        assert!(
            PositionEncoding::Utf16
                .encode_position("abc", 2, 1)
                .is_err()
        );
        assert!(
            PositionEncoding::Utf16
                .encode_position("abc", 0, 1)
                .is_err()
        );
        assert!(
            PositionEncoding::Utf16
                .encode_position("abc", 1, 0)
                .is_err()
        );
    }

    #[test]
    fn empty_file_has_line_one() {
        let position = PositionEncoding::Utf16.encode_position("", 1, 1).unwrap();
        assert_eq!(
            position,
            Position {
                line: 0,
                character: 0
            }
        );
        assert_eq!(
            PositionEncoding::Utf16.decode_position("", &position),
            Some((1, 1))
        );
    }
}
