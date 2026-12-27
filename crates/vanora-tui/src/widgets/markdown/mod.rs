//! Application presentation of Teahouse Markdown.

mod code;
mod latex;
#[cfg(test)]
pub(crate) mod legacy;
mod lovely_mermaid;
pub(crate) mod sdk;

pub(crate) use code::highlight_tool_line;
pub(crate) use sdk::{MarkdownLayout, close_layout};

/// Mermaid diagrams initialize the QuickJS renderer lazily on the first
/// ```` ```mermaid ```` fence, avoiding a 4 MiB thread stack and JS runtime
/// allocation when opening conversations without diagrams.
pub(crate) fn warm_mermaid_renderer() {}

/// The rail every code row of a fenced block starts with.
pub(crate) const CODE_BLOCK_RAIL: &str = "│";
/// The corner that closes a fenced code block.
pub(crate) const CODE_BLOCK_CLOSE: &str = "╰─";

/// The corner that opens a fenced code block, naming its language when the fence gives one.
pub(crate) fn code_block_opening(language: &str) -> String {
    let language = language.trim();
    if language.is_empty() {
        "╭─".to_owned()
    } else {
        format!("╭─ {language}")
    }
}

/// The gap between the rail and the code: the configured indent, less the rail's own column.
pub(crate) fn code_rail_indent(indent: &str) -> &str {
    let mut characters = indent.char_indices();
    match characters.next() {
        Some((_, ' ')) => &indent[1..],
        Some(_) => indent,
        None => " ",
    }
}
