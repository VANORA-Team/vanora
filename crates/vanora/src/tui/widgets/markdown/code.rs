//! Code fences, highlighting, and mermaid rendering.

use super::*;
use crate::tui::preferences::MarkdownMermaidMode;

pub(super) fn highlight_code_line(
    line: &str,
    language: &str,
    in_block_comment: &mut bool,
) -> Styled {
    let supported = matches!(
        language,
        "rust"
            | "rs"
            | "javascript"
            | "js"
            | "jsx"
            | "typescript"
            | "ts"
            | "tsx"
            | "python"
            | "py"
            | "json"
            | "jsonc"
            | "bash"
            | "sh"
            | "shell"
            | "zsh"
            | "go"
            | "toml"
            | "yaml"
            | "yml"
    );
    if !supported {
        let mut output = Styled::default();
        output.foreground("mdCodeBlock", line);
        return output;
    }

    let hash_comments = matches!(
        language,
        "python" | "py" | "bash" | "sh" | "shell" | "zsh" | "toml" | "yaml" | "yml"
    );
    let slash_comments = matches!(
        language,
        "rust" | "rs" | "javascript" | "js" | "jsx" | "typescript" | "ts" | "tsx" | "jsonc" | "go"
    );
    let mut output = Styled::default();
    let mut cursor = 0;

    while cursor < line.len() {
        let rest = &line[cursor..];
        if *in_block_comment {
            if let Some(end) = rest.find("*/") {
                let token_end = cursor + end + 2;
                output.foreground("syntaxComment", &line[cursor..token_end]);
                cursor = token_end;
                *in_block_comment = false;
            } else {
                output.foreground("syntaxComment", rest);
                break;
            }
            continue;
        }

        if (slash_comments && rest.starts_with("//")) || (hash_comments && rest.starts_with('#')) {
            output.foreground("syntaxComment", rest);
            break;
        }

        if slash_comments && rest.starts_with("/*") {
            if let Some(end) = rest[2..].find("*/") {
                let token_end = cursor + 2 + end + 2;
                output.foreground("syntaxComment", &line[cursor..token_end]);
                cursor = token_end;
            } else {
                output.foreground("syntaxComment", rest);
                *in_block_comment = true;
                break;
            }
            continue;
        }

        let character = rest
            .chars()
            .next()
            .expect("cursor points to a non-empty code suffix");
        if matches!(character, '\'' | '"' | '`') {
            let end = code_string_end(line, cursor, character);
            output.foreground("syntaxString", &line[cursor..end]);
            cursor = end;
            continue;
        }
        if character.is_ascii_digit() {
            let end = cursor
                + rest
                    .char_indices()
                    .take_while(|(_, character)| {
                        character.is_ascii_alphanumeric() || matches!(*character, '_' | '.')
                    })
                    .map(|(_, character)| character.len_utf8())
                    .sum::<usize>();
            output.foreground("syntaxNumber", &line[cursor..end]);
            cursor = end;
            continue;
        }
        if character == '_' || character.is_alphabetic() {
            let end = cursor
                + rest
                    .char_indices()
                    .take_while(|(_, character)| *character == '_' || character.is_alphanumeric())
                    .map(|(_, character)| character.len_utf8())
                    .sum::<usize>();
            let token = &line[cursor..end];
            let color = if code_literal(language, token) {
                "syntaxNumber"
            } else if code_keyword(language, token) {
                "syntaxKeyword"
            } else if token.chars().next().is_some_and(char::is_uppercase) {
                "syntaxType"
            } else {
                let suffix = rest[end - cursor..].trim_start();
                if suffix.starts_with('(') {
                    "syntaxFunction"
                } else {
                    "syntaxVariable"
                }
            };
            output.foreground(color, token);
            cursor = end;
            continue;
        }

        let mut token = String::new();
        token.push(character);
        if matches!(
            character,
            '=' | '+' | '-' | '*' | '/' | '%' | '!' | '<' | '>' | '&' | '|' | '^' | '~'
        ) {
            output.foreground("syntaxOperator", &token);
        } else if character.is_ascii_punctuation() {
            output.foreground("syntaxPunctuation", &token);
        } else {
            output.foreground("mdCodeBlock", &token);
        }
        cursor += character.len_utf8();
    }

    output
}

/// Highlights one output line as `language`, carrying block-comment state across rows.
///
/// This is the fence highlighter the markdown renderer uses, exposed for the tool card's read
/// preview. A language outside the highlighter's set falls back to plain code styling.
pub(crate) fn highlight_tool_line(
    language: &str,
    line: &str,
    in_block_comment: &mut bool,
) -> Vec<Span<'static>> {
    highlight_code_line(line, language, in_block_comment).spans
}

fn code_string_end(line: &str, start: usize, delimiter: char) -> usize {
    let mut escaped = false;
    for (offset, character) in line[start + delimiter.len_utf8()..].char_indices() {
        if escaped {
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if character == delimiter {
            return start + delimiter.len_utf8() + offset + character.len_utf8();
        }
    }
    line.len()
}

fn code_keyword(language: &str, token: &str) -> bool {
    let words: &[&str] = match language {
        "rust" | "rs" => &[
            "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
            "extern", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move",
            "mut", "pub", "ref", "return", "self", "Self", "static", "struct", "super", "trait",
            "type", "unsafe", "use", "where", "while",
        ],
        "javascript" | "js" | "jsx" | "typescript" | "ts" | "tsx" => &[
            "async",
            "await",
            "break",
            "case",
            "catch",
            "class",
            "const",
            "continue",
            "default",
            "delete",
            "do",
            "else",
            "export",
            "extends",
            "finally",
            "for",
            "from",
            "function",
            "if",
            "import",
            "in",
            "instanceof",
            "let",
            "new",
            "of",
            "return",
            "super",
            "switch",
            "this",
            "throw",
            "try",
            "typeof",
            "var",
            "void",
            "while",
            "yield",
        ],
        "python" | "py" => &[
            "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del",
            "elif", "else", "except", "finally", "for", "from", "global", "if", "import", "in",
            "is", "lambda", "match", "nonlocal", "not", "or", "pass", "raise", "return", "try",
            "while", "with", "yield",
        ],
        "json" | "jsonc" => &[],
        "bash" | "sh" | "shell" | "zsh" => &[
            "case", "do", "done", "elif", "else", "esac", "fi", "for", "function", "if", "in",
            "select", "then", "until", "while",
        ],
        "go" => &[
            "break",
            "case",
            "chan",
            "const",
            "continue",
            "default",
            "defer",
            "else",
            "fallthrough",
            "for",
            "func",
            "go",
            "goto",
            "if",
            "import",
            "interface",
            "map",
            "package",
            "range",
            "return",
            "select",
            "struct",
            "switch",
            "type",
            "var",
        ],
        "toml" | "yaml" | "yml" => &[],
        _ => &[],
    };
    words.contains(&token)
}

fn code_literal(language: &str, token: &str) -> bool {
    match language {
        "rust" | "rs" => matches!(token, "true" | "false"),
        "go" => matches!(token, "true" | "false" | "nil"),
        "javascript" | "js" | "jsx" | "typescript" | "ts" | "tsx" => {
            matches!(token, "true" | "false" | "null" | "undefined")
        }
        "python" | "py" => matches!(token, "True" | "False" | "None"),
        "json" | "jsonc" => matches!(token, "true" | "false" | "null"),
        "toml" => matches!(token, "true" | "false"),
        "yaml" | "yml" => matches!(
            token,
            "true" | "false" | "True" | "False" | "TRUE" | "FALSE" | "null" | "Null" | "NULL"
        ),
        _ => false,
    }
}

pub(super) fn parse_markdown_fence(line: &str) -> Option<(char, usize, &str)> {
    let indentation = line.bytes().take_while(|byte| *byte == b' ').count();
    if indentation > 3 {
        return None;
    }
    let marker = line.get(indentation..)?;
    let fence_char = marker.chars().next()?;
    if !matches!(fence_char, '`' | '~') {
        return None;
    }
    let fence_len = marker.chars().take_while(|ch| *ch == fence_char).count();
    (fence_len >= 3).then(|| (fence_char, fence_len, marker[fence_len..].trim()))
}

pub(super) fn is_closing_fence(line: &str, fence_char: char, minimum_len: usize) -> bool {
    let Some((candidate, length, trailing)) = parse_markdown_fence(line) else {
        return false;
    };
    candidate == fence_char && length >= minimum_len && trailing.is_empty()
}

fn fence_closer_index(
    lines: &[&str],
    start: usize,
    fence_char: char,
    minimum_len: usize,
) -> Option<usize> {
    (start..lines.len()).find(|&index| is_closing_fence(lines[index], fence_char, minimum_len))
}

pub(super) fn is_partial_closing_fence_prefix(
    line: &str,
    fence_char: char,
    minimum_len: usize,
) -> bool {
    let indentation = line.bytes().take_while(|byte| *byte == b' ').count();
    if indentation > 3 {
        return false;
    }
    let marker = &line[indentation..];
    let marker_len = marker.chars().count();
    marker_len > 0
        && marker_len < minimum_len
        && marker.chars().all(|character| character == fence_char)
}

/// Renders a complete fenced mermaid block to rows with the code-block indent.
///
/// Returns the index past the closing fence and the rows, or `None` when the fence is not a
/// mermaid block or its closer is not in this segment.
pub(super) fn render_mermaid_fence(
    lines: &[&str],
    index: usize,
    fence_char: char,
    fence_len: usize,
    language_name: &str,
    width: usize,
) -> Option<(usize, Vec<Row>)> {
    if language_name != "mermaid"
        || crate::tui::preferences::markdown_mermaid() == MarkdownMermaidMode::Off
    {
        return None;
    }
    let close_index = fence_closer_index(lines, index + 1, fence_char, fence_len)?;
    let indent = crate::tui::preferences::markdown_code_block_indent();
    let source = lines[index + 1..close_index].join("\n");
    let diagram_width = width.saturating_sub(display_width(&indent));
    // pi's embedded renderer covers every grammar the transcript knows; the small Rust renderer
    // stays as the fallback for a JS refusal, a load failure, or art wider than the row.
    let rendered = super::lovely_mermaid::render(&source, diagram_width)
        .or_else(|| mermaid::render(&source, diagram_width))?;
    let rows = rendered
        .into_iter()
        .map(|line| {
            let mut row = Styled::default();
            row.plain(&indent);
            row.extend_spans(line.spans);
            row.spans
        })
        .collect();
    Some((close_index + 1, rows))
}
