//! Vanora's code highlighting palette.

use crate::theme;
use ratatui::{
    style::{Color, Style},
    text::Span,
};
use vanora_tui_sdk::markdown::code::CodeStyle;

pub(super) fn code_style() -> CodeStyle {
    // Styled::run treated a reset foreground as unset. Keep the same effective
    // styles when the theme leaves a code color to the terminal.
    let fg = |token: &str| Style {
        fg: theme::color(token).filter(|color| *color != Color::Reset),
        ..Style::default()
    };
    CodeStyle {
        plain: fg("mdCodeBlock"),
        comment: fg("syntaxComment"),
        keyword: fg("syntaxKeyword"),
        function: fg("syntaxFunction"),
        variable: fg("syntaxVariable"),
        string: fg("syntaxString"),
        number: fg("syntaxNumber"),
        type_name: fg("syntaxType"),
        operator: fg("syntaxOperator"),
        punctuation: fg("syntaxPunctuation"),
    }
}

/// Highlights one output line using the same highlighter as fenced Markdown.
pub(crate) fn highlight_tool_line(
    language: &str,
    line: &str,
    in_block_comment: &mut bool,
) -> Vec<Span<'static>> {
    vanora_tui_sdk::markdown::code::highlight_code_line(
        line,
        language,
        in_block_comment,
        &code_style(),
    )
}
