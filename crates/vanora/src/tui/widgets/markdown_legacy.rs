//! Frozen copy of the ANSI markdown renderer, kept as the migration oracle.
//!
//! The transcript renders markdown as ratatui lines now; `markdown` must paint the same cells this
//! renderer produced. Nothing here is compiled into the binary, and it is not maintained: it is a
//! verbatim copy of the renderer as it stood before the conversion, so a failure means the new
//! renderer changed something the user could see.
//!
//! Provenance: `e67a50c62:crates/vanora-tui/src/lib.rs` lines 21125 through 23408, which is the
//! whole markdown call graph (`#[derive(Clone)] struct MarkdownReference` through the closing brace
//! of `is_markdown_rule`). Base lines 22548 through 22669, the terminal hyperlink-capability probes,
//! are not part of that call graph and stayed in `lib.rs`. Diffing the extraction against this file
//! reports three hunks, each a visibility keyword only: `MarkdownLayout`, `append_markdown_layout`
//! and `close_markdown_layout` are `pub(crate)` so the transcript tests and the oracle can drive
//! them. No function body differs from the base commit.

use std::collections::BTreeMap;

use unicode_segmentation::UnicodeSegmentation;

use crate::tui::{
    display_width, is_cjk_break_grapheme, terminal_hyperlink_target, terminal_supports_hyperlinks,
    theme, trim_line_end_keeping_ansi, wrap_text,
};

/// Renders inline text with an explicit hyperlink setting, for the oracle.
pub(crate) fn render_inline_text(text: &str, hyperlinks: bool) -> String {
    let references = BTreeMap::new();
    let context = MarkdownInlineContext {
        references: &references,
        hyperlinks,
    };
    render_inline_markdown_with_context(text, INLINE_TEXT, &context)
}

/// Renders one markdown segment and its fence closer, the way the transcript used to.
pub(crate) fn render_markdown(text: &str, width: usize) -> String {
    let mut layout = MarkdownLayout::default();
    let mut output = String::new();
    append_markdown_layout(&mut output, text, &mut layout, width);
    let accumulated_ends_with_newline = output.ends_with('\n');
    close_markdown_layout(&mut output, &layout, accumulated_ends_with_newline);
    output
}

#[derive(Clone)]
struct MarkdownReference {
    destination: String,
}

#[derive(Clone, Default)]
pub(crate) struct MarkdownLayout {
    fence: Option<MarkdownFenceLayout>,
    width: usize,
    references: BTreeMap<String, MarkdownReference>,
    lists: Vec<MarkdownListLevel>,
    in_html_comment: bool,
}

#[derive(Clone)]
struct MarkdownFenceLayout {
    character: char,
    minimum_length: usize,
    language: String,
    in_block_comment: bool,
}

#[derive(Clone)]
struct MarkdownListLevel {
    indent: usize,
    depth: usize,
    ordered: bool,
    next_number: u64,
    marker_width: usize,
}

struct MarkdownListMarker<'a> {
    indent: usize,
    ordered: bool,
    number: u64,
    task: Option<bool>,
    content: &'a str,
}

struct MarkdownInlineContext<'a> {
    references: &'a BTreeMap<String, MarkdownReference>,
    hyperlinks: bool,
}

fn push_markdown_line(output: &mut String, line: &str, has_newline: bool) {
    output.push_str(line);
    if has_newline {
        output.push('\n');
    }
}

fn push_markdown_lines(output: &mut String, lines: &[String], final_newline: bool) {
    for (index, line) in lines.iter().enumerate() {
        output.push_str(line);
        if index + 1 < lines.len() || final_newline {
            output.push('\n');
        }
    }
}

fn add_markdown_block_spacing(output: &mut String, last_was_paragraph: &mut bool) {
    if *last_was_paragraph && !output.is_empty() && !output.ends_with("\n\n") {
        output.push('\n');
    }
    *last_was_paragraph = false;
}

pub(crate) fn append_markdown_layout(
    output: &mut String,
    text: &str,
    layout: &mut MarkdownLayout,
    width: usize,
) {
    layout.width = width.max(1);
    let normalized = text.replace('\t', "   ");
    let lines = normalized.split('\n').collect::<Vec<_>>();
    let definitions = collect_markdown_references(&lines, layout);
    let mut index = 0;
    let mut last_was_paragraph = false;
    while index < lines.len() {
        let line = lines[index];
        if index + 1 == lines.len() && line.is_empty() && normalized.ends_with('\n') {
            break;
        }
        let has_newline = index + 1 < lines.len();

        if layout.in_html_comment {
            if let Some(end) = line.find("-->") {
                layout.in_html_comment = false;
                let rest = line[end + 3..].trim();
                if !rest.is_empty() {
                    push_markdown_line(
                        output,
                        &render_inline_markdown_with_context(
                            rest,
                            INLINE_TEXT,
                            &layout_context(layout),
                        ),
                        has_newline,
                    );
                }
            }
            index += 1;
            continue;
        }

        if layout.fence.is_some() {
            let (character, minimum_length, language) = {
                let fence = layout.fence.as_ref().expect("fence exists");
                (
                    fence.character,
                    fence.minimum_length,
                    fence.language.clone(),
                )
            };
            if is_closing_fence(line, character, minimum_length) {
                layout.fence = None;
                push_markdown_line(
                    output,
                    &theme::foreground("mdCodeBlockBorder", super::markdown::CODE_BLOCK_CLOSE),
                    has_newline,
                );
                if index + 1 < lines.len() && !lines[index + 1].is_empty() {
                    push_markdown_line(output, "", true);
                }
                index += 1;
                continue;
            }
            if index + 1 == lines.len()
                && !normalized.ends_with('\n')
                && is_partial_closing_fence_prefix(line, character, minimum_length)
            {
                index += 1;
                continue;
            }
            let highlighted = {
                let fence = layout.fence.as_mut().expect("fence exists");
                highlight_code_line(line, &language, &mut fence.in_block_comment)
            };
            push_markdown_line(
                output,
                &format!(
                    "{}{highlighted}",
                    theme::foreground(
                        "mdCodeBlockBorder",
                        &format!("{} ", super::markdown::CODE_BLOCK_RAIL)
                    )
                ),
                has_newline,
            );
            index += 1;
            continue;
        }

        if let Some((fence_char, fence_len, language)) = parse_markdown_fence(line) {
            add_markdown_block_spacing(output, &mut last_was_paragraph);
            let opening = super::markdown::code_block_opening(language);
            push_markdown_line(
                output,
                &theme::foreground("mdCodeBlockBorder", &opening),
                has_newline,
            );
            layout.lists.clear();
            layout.fence = Some(MarkdownFenceLayout {
                character: fence_char,
                minimum_length: fence_len,
                language: language
                    .split(|character: char| character.is_whitespace() || character == ',')
                    .next()
                    .unwrap_or_default()
                    .to_ascii_lowercase(),
                in_block_comment: false,
            });
            index += 1;
            continue;
        }

        let trimmed_line = line.trim_start();
        let latex_opening = if trimmed_line.starts_with("$$") {
            Some(("$$", "$$"))
        } else if trimmed_line.starts_with("\\[") {
            Some(("\\[", "\\]"))
        } else {
            None
        };
        if let Some((opening, closing)) = latex_opening {
            add_markdown_block_spacing(output, &mut last_was_paragraph);
            let opening_offset = line.find(opening).unwrap_or(0) + opening.len();
            let closed_on_line = line[opening_offset..].contains(closing);
            let mut end_index = index;
            if !closed_on_line {
                end_index = index + 1;
                while end_index < lines.len() {
                    if lines[end_index].contains(closing) {
                        break;
                    }
                    end_index += 1;
                }
                end_index = end_index.min(lines.len() - 1);
            }
            layout.lists.clear();
            for line_index in index..=end_index {
                let line_has_newline = line_index + 1 < lines.len();
                push_markdown_line(output, lines[line_index].trim_end(), line_has_newline);
            }
            index = end_index + 1;
            continue;
        }

        if is_markdown_html_block_start(line) {
            add_markdown_block_spacing(output, &mut last_was_paragraph);
            layout.lists.clear();
            let mut end_index = index;
            while end_index + 1 < lines.len() && !lines[end_index + 1].trim().is_empty() {
                end_index += 1;
            }
            for line_index in index..=end_index {
                let content = strip_inline_html_comments(lines[line_index]);
                if content.trim().is_empty() {
                    continue;
                }
                let line_has_newline = line_index + 1 < lines.len();
                push_markdown_line(output, content.trim_end(), line_has_newline);
            }
            index = end_index + 1;
            continue;
        }

        if definitions[index] {
            if index + 1 < lines.len() && lines[index + 1].is_empty() {
                index += 1;
            }
            index += 1;
            continue;
        }

        if let Some((table, consumed)) = parse_markdown_table(&lines, index) {
            add_markdown_block_spacing(output, &mut last_was_paragraph);
            layout.lists.clear();
            let context = layout_context(layout);
            let rendered = render_markdown_table(&table, layout.width, &context);
            let last_source_line = index + consumed - 1;
            let last_has_newline = last_source_line + 1 < lines.len();
            let add_blank = lines
                .get(last_source_line + 1)
                .is_some_and(|line| !line.is_empty());
            push_markdown_lines(output, &rendered, last_has_newline);
            if add_blank {
                push_markdown_line(output, "", true);
            }
            index += consumed;
            continue;
        }

        if let Some((level, heading)) = markdown_heading(line) {
            add_markdown_block_spacing(output, &mut last_was_paragraph);
            layout.lists.clear();
            let mut style = INLINE_HEADING | INLINE_TEXT | INLINE_BOLD;
            if level == 1 {
                style |= INLINE_UNDERLINE;
            }
            let styled_text = if level >= 3 {
                format!("{} {heading}", "#".repeat(level))
            } else {
                heading.to_owned()
            };
            let rendered =
                render_inline_markdown_with_context(&styled_text, style, &layout_context(layout));
            push_markdown_line(output, &rendered, has_newline);
            if index + 1 < lines.len() && !lines[index + 1].is_empty() {
                push_markdown_line(output, "", true);
            }
            index += 1;
            continue;
        }

        if let Some((depth, inner)) = parse_markdown_quote_line(line) {
            add_markdown_block_spacing(output, &mut last_was_paragraph);
            layout.lists.clear();
            let context = layout_context(layout);
            let content_width = layout.width.saturating_sub(2 * depth).max(1);
            let content_lines = render_quoted_markdown(inner, content_width, &context);
            let prefix = format!("{} ", theme::foreground("mdQuoteBorder", "│")).repeat(depth);
            let rendered = content_lines
                .into_iter()
                .map(|content| format!("{prefix}{content}"))
                .collect::<Vec<_>>();
            push_markdown_lines(output, &rendered, has_newline);
            index += 1;
            continue;
        }

        if let Some(marker) = parse_markdown_list_marker(line) {
            add_markdown_block_spacing(output, &mut last_was_paragraph);
            let rendered = render_markdown_list_item(marker, layout);
            push_markdown_lines(output, &rendered, has_newline);
            index += 1;
            continue;
        }

        if !layout.lists.is_empty() && !line.trim().is_empty() && line.starts_with(' ') {
            let level = layout.lists.last().expect("list level exists");
            let prefix = format!(
                "{}{}",
                "    ".repeat(level.depth),
                " ".repeat(level.marker_width)
            );
            let content_width = layout.width.saturating_sub(display_width(&prefix)).max(1);
            let rendered = render_inline_markdown_with_context(
                line.trim_start(),
                INLINE_TEXT,
                &layout_context(layout),
            );
            let wrapped = wrap_text(&rendered, content_width);
            let rendered = wrapped
                .into_iter()
                .map(|content| format!("{prefix}{content}"))
                .collect::<Vec<_>>();
            push_markdown_lines(output, &rendered, has_newline);
            index += 1;
            continue;
        }

        layout.lists.clear();

        let trimmed = line.trim_start();
        if let Some(comment_start) = trimmed.find("<!--")
            && trimmed[..comment_start].trim().is_empty()
        {
            if let Some(end) = trimmed[comment_start + 4..].find("-->") {
                let rest = trimmed[comment_start + 4 + end + 3..].trim();
                if rest.is_empty() {
                    if index + 1 < lines.len() && lines[index + 1].is_empty() {
                        index += 1;
                    }
                    index += 1;
                    continue;
                }
            } else {
                layout.in_html_comment = true;
                index += 1;
                continue;
            }
        }

        if is_markdown_rule(line) {
            add_markdown_block_spacing(output, &mut last_was_paragraph);
            push_markdown_line(
                output,
                &theme::foreground("mdHr", &"─".repeat(layout.width.min(80))),
                has_newline,
            );
            if index + 1 < lines.len() && !lines[index + 1].is_empty() {
                push_markdown_line(output, "", true);
            }
            index += 1;
            continue;
        }

        if line.is_empty() {
            last_was_paragraph = false;
            if has_newline {
                output.push('\n');
            }
            index += 1;
            continue;
        }

        let rendered =
            render_inline_markdown_with_context(trimmed, INLINE_TEXT, &layout_context(layout));
        push_markdown_line(output, &rendered, has_newline);
        last_was_paragraph = true;
        index += 1;
    }
}

fn layout_context(layout: &MarkdownLayout) -> MarkdownInlineContext<'_> {
    MarkdownInlineContext {
        references: &layout.references,
        hyperlinks: terminal_supports_hyperlinks(),
    }
}

pub(crate) fn close_markdown_layout(
    output: &mut String,
    layout: &MarkdownLayout,
    accumulated_ends_with_newline: bool,
) {
    if layout.fence.is_some() {
        if !accumulated_ends_with_newline {
            output.push('\n');
        }
        output.push_str(&theme::foreground(
            "mdCodeBlockBorder",
            super::markdown::CODE_BLOCK_CLOSE,
        ));
    }
}

fn is_markdown_html_block_start(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.starts_with("<!--")
        || trimmed.starts_with("<!DOCTYPE")
        || trimmed.starts_with("<?")
        || trimmed.starts_with("<![CDATA[")
    {
        return true;
    }
    let Some(rest) = trimmed.strip_prefix('<') else {
        return false;
    };
    let rest = rest.strip_prefix('/').unwrap_or(rest);
    let tag = rest
        .chars()
        .take_while(|character| character.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase();
    matches!(
        tag.as_str(),
        "address"
            | "article"
            | "aside"
            | "base"
            | "basefont"
            | "blockquote"
            | "body"
            | "caption"
            | "center"
            | "col"
            | "colgroup"
            | "dd"
            | "details"
            | "dialog"
            | "dir"
            | "div"
            | "dl"
            | "dt"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "frame"
            | "frameset"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "head"
            | "header"
            | "hr"
            | "html"
            | "iframe"
            | "legend"
            | "li"
            | "link"
            | "main"
            | "menu"
            | "menuitem"
            | "nav"
            | "noframes"
            | "ol"
            | "optgroup"
            | "option"
            | "p"
            | "param"
            | "search"
            | "section"
            | "summary"
            | "table"
            | "tbody"
            | "td"
            | "tfoot"
            | "th"
            | "thead"
            | "title"
            | "tr"
            | "track"
            | "ul"
    )
}

fn strip_inline_html_comments(line: &str) -> String {
    let mut output = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(start) = rest.find("<!--") {
        output.push_str(&rest[..start]);
        if let Some(end) = rest[start + 4..].find("-->") {
            rest = &rest[start + 4 + end + 3..];
        } else {
            rest = "";
            break;
        }
    }
    output.push_str(rest);
    output
}

fn parse_reference_definition(line: &str) -> Option<(String, String)> {
    let indentation = line.bytes().take_while(|byte| *byte == b' ').count();
    if indentation > 3 {
        return None;
    }
    let rest = line.get(indentation..)?;
    let rest = rest.strip_prefix('[')?;
    let closing = rest.find(']')?;
    let label = &rest[..closing];
    if label.is_empty() {
        return None;
    }
    let after_label = rest[closing + 1..].strip_prefix(':')?;
    let destination = after_label.trim_start();
    if destination.is_empty() {
        return None;
    }
    let destination = if let Some(rest) = destination.strip_prefix('<') {
        let end = rest.find('>')?;
        &rest[..end]
    } else {
        destination
            .split(|character: char| character.is_whitespace())
            .next()
            .unwrap_or_default()
    };
    if destination.is_empty() {
        return None;
    }
    Some((
        normalize_reference_label(label),
        unescape_markdown(destination),
    ))
}

fn normalize_reference_label(label: &str) -> String {
    label
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn collect_markdown_references(lines: &[&str], layout: &mut MarkdownLayout) -> Vec<bool> {
    let mut definitions = vec![false; lines.len()];
    let mut fence: Option<(char, usize)> = None;
    for (index, line) in lines.iter().enumerate() {
        if let Some((character, minimum_length)) = fence {
            if is_closing_fence(line, character, minimum_length) {
                fence = None;
            }
            continue;
        }
        if let Some((character, minimum_length, _)) = parse_markdown_fence(line) {
            fence = Some((character, minimum_length));
            continue;
        }
        if let Some((label, destination)) = parse_reference_definition(line) {
            layout
                .references
                .entry(label)
                .or_insert(MarkdownReference { destination });
            definitions[index] = true;
        }
    }
    definitions
}

fn parse_markdown_quote_line(line: &str) -> Option<(usize, &str)> {
    let mut cursor = 0;
    let mut depth = 0;
    loop {
        let spaces = line[cursor..]
            .bytes()
            .take_while(|byte| *byte == b' ')
            .count()
            .min(3);
        let marker = cursor + spaces;
        if line.as_bytes().get(marker) != Some(&b'>') {
            break;
        }
        depth += 1;
        cursor = marker + 1;
        if line.as_bytes().get(cursor) == Some(&b' ') {
            cursor += 1;
        }
    }
    (depth > 0).then(|| (depth, &line[cursor..]))
}

fn parse_markdown_list_marker(line: &str) -> Option<MarkdownListMarker<'_>> {
    let indent = line.bytes().take_while(|byte| *byte == b' ').count();
    let rest = &line[indent..];
    let bytes = rest.as_bytes();
    let unordered = (bytes.len() >= 2
        && matches!(bytes[0], b'-' | b'+' | b'*')
        && (bytes[1] == b' ' || bytes[1] == b'\t'))
        || (bytes.len() == 1 && matches!(bytes[0], b'-' | b'+' | b'*'));
    let (ordered, number, marker_end) = if unordered {
        (false, 1, 1)
    } else {
        let digits = bytes
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        let delimiter = bytes.get(digits).copied();
        if digits == 0
            || digits > 9
            || !matches!(delimiter, Some(b'.') | Some(b')'))
            || !bytes
                .get(digits + 1)
                .is_some_and(|byte| *byte == b' ' || *byte == b'\t')
        {
            return None;
        }
        let number = rest[..digits].parse::<u64>().ok()?;
        (true, number, digits + 1)
    };
    let mut content = rest[marker_end..].trim_start_matches([' ', '\t']);
    let mut task = None;
    if let Some(rest) = content
        .strip_prefix("[x]")
        .or_else(|| content.strip_prefix("[X]"))
        && (rest.is_empty() || rest.starts_with([' ', '\t']))
    {
        task = Some(true);
        content = rest.trim_start_matches([' ', '\t']);
    } else if let Some(rest) = content.strip_prefix("[ ]")
        && (rest.is_empty() || rest.starts_with([' ', '\t']))
    {
        task = Some(false);
        content = rest.trim_start_matches([' ', '\t']);
    }
    Some(MarkdownListMarker {
        indent,
        ordered,
        number,
        task,
        content,
    })
}

fn update_markdown_list_stack(
    layout: &mut MarkdownLayout,
    indent: usize,
    ordered: bool,
    start_number: u64,
) -> (usize, u64) {
    while layout
        .lists
        .last()
        .is_some_and(|level| indent < level.indent)
    {
        layout.lists.pop();
    }
    let marker_width = if ordered {
        start_number.to_string().len() + 2
    } else {
        2
    };
    match layout.lists.last() {
        None => layout.lists.push(MarkdownListLevel {
            indent,
            depth: 0,
            ordered,
            next_number: start_number,
            marker_width,
        }),
        Some(level) if indent > level.indent => {
            let depth = level.depth + 1;
            layout.lists.push(MarkdownListLevel {
                indent,
                depth,
                ordered,
                next_number: start_number,
                marker_width,
            });
        }
        Some(level) if indent == level.indent && level.ordered != ordered => {
            let depth = level.depth;
            *layout.lists.last_mut().expect("list level exists") = MarkdownListLevel {
                indent,
                depth,
                ordered,
                next_number: start_number,
                marker_width,
            };
        }
        Some(_) => {}
    }
    let level = layout.lists.last_mut().expect("list level exists");
    let number = level.next_number;
    level.next_number = number.saturating_add(1);
    (level.depth, number)
}

fn render_markdown_list_item(
    marker: MarkdownListMarker<'_>,
    layout: &mut MarkdownLayout,
) -> Vec<String> {
    let (depth, number) =
        update_markdown_list_stack(layout, marker.indent, marker.ordered, marker.number);
    let bullet = if marker.ordered {
        format!("{number}. ")
    } else {
        "- ".to_owned()
    };
    let task = marker.task.map(|checked| {
        if checked {
            "[x] ".to_owned()
        } else {
            "[ ] ".to_owned()
        }
    });
    let marker_text = format!("{bullet}{}", task.as_deref().unwrap_or_default());
    let marker_width = display_width(&marker_text);
    if let Some(level) = layout.lists.last_mut() {
        level.marker_width = marker_width;
    }
    let indent = "    ".repeat(depth);
    let first_prefix = format!(
        "{indent}{}",
        theme::foreground("mdListBullet", &marker_text)
    );
    let continuation_prefix = format!("{indent}{}", " ".repeat(marker_width));
    let content_width = layout
        .width
        .saturating_sub(display_width(&first_prefix))
        .max(1);
    let rendered =
        render_inline_markdown_with_context(marker.content, INLINE_TEXT, &layout_context(layout));
    let wrapped = wrap_text(&rendered, content_width);
    let mut lines = Vec::new();
    for (index, content) in wrapped.into_iter().enumerate() {
        if index == 0 {
            lines.push(format!("{first_prefix}{content}"));
        } else {
            lines.push(format!("{continuation_prefix}{content}"));
        }
    }
    if lines.is_empty() {
        lines.push(first_prefix);
    }
    lines
}

fn render_quoted_markdown(
    inner: &str,
    width: usize,
    context: &MarkdownInlineContext<'_>,
) -> Vec<String> {
    if let Some(marker) = parse_markdown_list_marker(inner) {
        let bullet = if marker.ordered {
            format!("{}. ", marker.number)
        } else {
            "- ".to_owned()
        };
        let task = marker.task.map(|checked| {
            if checked {
                "[x] ".to_owned()
            } else {
                "[ ] ".to_owned()
            }
        });
        let marker_text = format!("{bullet}{}", task.as_deref().unwrap_or_default());
        let prefix = theme::foreground("mdListBullet", &marker_text);
        let content_width = width.saturating_sub(display_width(&prefix)).max(1);
        let rendered = render_inline_markdown_with_context(
            marker.content,
            INLINE_QUOTE | INLINE_ITALIC | INLINE_TEXT,
            context,
        );
        return wrap_text(&rendered, content_width)
            .into_iter()
            .enumerate()
            .map(|(index, content)| {
                if index == 0 {
                    format!("{prefix}{content}")
                } else {
                    format!("{}{content}", " ".repeat(display_width(&marker_text)))
                }
            })
            .collect();
    }
    if let Some((level, heading)) = markdown_heading(inner) {
        let mut style = INLINE_HEADING | INLINE_TEXT | INLINE_BOLD;
        if level == 1 {
            style |= INLINE_UNDERLINE;
        }
        let styled_text = if level >= 3 {
            format!("{} {heading}", "#".repeat(level))
        } else {
            heading.to_owned()
        };
        let rendered = render_inline_markdown_with_context(&styled_text, style, context);
        return wrap_text(&rendered, width);
    }
    if inner.is_empty() {
        return vec![String::new()];
    }
    let rendered = render_inline_markdown_with_context(
        inner,
        INLINE_QUOTE | INLINE_ITALIC | INLINE_TEXT,
        context,
    );
    wrap_text(&rendered, width)
}

fn is_table_delimiter(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    let trimmed = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let trimmed = trimmed.strip_suffix('|').unwrap_or(trimmed);
    let cells = trimmed.split('|').collect::<Vec<_>>();
    if cells.is_empty() {
        return false;
    }
    cells.iter().all(|cell| {
        let cell = cell.trim();
        let cell = cell.strip_prefix(':').unwrap_or(cell);
        let cell = cell.strip_suffix(':').unwrap_or(cell);
        !cell.is_empty() && cell.chars().all(|character| character == '-')
    })
}

struct MarkdownTable {
    header: Vec<String>,
    rows: Vec<Vec<String>>,
    raw: Vec<String>,
}

fn split_table_row(line: &str) -> Vec<String> {
    let trimmed = line.trim();
    let trimmed = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut in_code = false;
    let mut escaped = false;
    let mut ending_pipe = false;
    for character in trimmed.chars() {
        if escaped {
            if character == '|' {
                current.push('|');
            } else {
                current.push('\\');
                current.push(character);
            }
            escaped = false;
            ending_pipe = false;
            continue;
        }
        if character == '\\' {
            escaped = true;
            continue;
        }
        if character == '`' {
            in_code = !in_code;
        }
        if character == '|' && !in_code {
            cells.push(current.trim().to_owned());
            current.clear();
            ending_pipe = true;
        } else {
            current.push(character);
            ending_pipe = false;
        }
    }
    if escaped {
        current.push('\\');
    }
    if !ending_pipe || !current.trim().is_empty() {
        cells.push(current.trim().to_owned());
    }
    cells
}

fn parse_markdown_table(lines: &[&str], start: usize) -> Option<(MarkdownTable, usize)> {
    if start + 1 >= lines.len() || !is_table_delimiter(lines[start + 1]) {
        return None;
    }
    if !lines[start + 1].contains('|') && !lines[start].contains('|') {
        return None;
    }
    let header = split_table_row(lines[start]);
    if header.is_empty() {
        return None;
    }
    let mut rows = Vec::new();
    let mut raw = vec![lines[start].to_owned(), lines[start + 1].to_owned()];
    let mut index = start + 2;
    while index < lines.len() {
        let line = lines[index];
        if line.trim().is_empty()
            || parse_markdown_fence(line).is_some()
            || markdown_heading(line).is_some()
            || is_markdown_rule(line)
            || parse_markdown_quote_line(line).is_some()
            || parse_markdown_list_marker(line).is_some()
            || !line.contains('|')
        {
            break;
        }
        let mut row = split_table_row(line);
        row.resize(header.len(), String::new());
        rows.push(row);
        raw.push(line.to_owned());
        index += 1;
    }
    Some((MarkdownTable { header, rows, raw }, index - start))
}

fn longest_word_width(text: &str, maximum: usize) -> usize {
    text.split_whitespace()
        .map(display_width)
        .max()
        .unwrap_or(0)
        .min(maximum)
}

fn render_markdown_table(
    table: &MarkdownTable,
    width: usize,
    context: &MarkdownInlineContext<'_>,
) -> Vec<String> {
    let columns = table.header.len();
    if columns == 0 {
        return Vec::new();
    }
    let border_overhead = 3 * columns + 1;
    let available_for_cells = width.saturating_sub(border_overhead);
    if available_for_cells < columns {
        return table
            .raw
            .iter()
            .flat_map(|line| wrap_text(line, width))
            .collect();
    }
    let rendered_header = table
        .header
        .iter()
        .map(|cell| render_inline_markdown_with_context(cell, INLINE_TEXT, context))
        .collect::<Vec<_>>();
    let rendered_rows = table
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| render_inline_markdown_with_context(cell, INLINE_TEXT, context))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();

    let mut natural_widths = vec![0usize; columns];
    let mut minimum_word_widths = vec![1usize; columns];
    for (index, cell) in rendered_header.iter().enumerate() {
        natural_widths[index] = display_width(cell);
        minimum_word_widths[index] = longest_word_width(cell, 30).max(1);
    }
    for row in &rendered_rows {
        for (index, cell) in row.iter().enumerate() {
            natural_widths[index] = natural_widths[index].max(display_width(cell));
            minimum_word_widths[index] =
                minimum_word_widths[index].max(longest_word_width(cell, 30).max(1));
        }
    }

    let mut minimum_widths = minimum_word_widths.clone();
    let mut minimum_cells_width = minimum_widths.iter().sum::<usize>();
    if minimum_cells_width > available_for_cells {
        minimum_widths = vec![1usize; columns];
        let remaining = available_for_cells.saturating_sub(columns);
        if remaining > 0 {
            let total_weight = minimum_word_widths
                .iter()
                .map(|width| width.saturating_sub(1))
                .sum::<usize>();
            let growth = minimum_word_widths
                .iter()
                .map(|width| {
                    let weight = width.saturating_sub(1);
                    (weight * remaining).checked_div(total_weight).unwrap_or(0)
                })
                .collect::<Vec<_>>();
            for (index, width) in minimum_widths.iter_mut().enumerate() {
                *width += growth[index];
            }
            let allocated = growth.iter().sum::<usize>();
            let mut leftover = remaining.saturating_sub(allocated);
            for width in &mut minimum_widths {
                if leftover == 0 {
                    break;
                }
                *width += 1;
                leftover -= 1;
            }
        }
        minimum_cells_width = minimum_widths.iter().sum::<usize>();
    }

    let total_natural_width = natural_widths.iter().sum::<usize>() + border_overhead;
    let column_widths = if total_natural_width <= width {
        natural_widths
            .iter()
            .enumerate()
            .map(|(index, width)| (*width).max(minimum_widths[index]))
            .collect::<Vec<_>>()
    } else {
        let total_grow_potential = natural_widths
            .iter()
            .enumerate()
            .map(|(index, width)| width.saturating_sub(minimum_widths[index]))
            .sum::<usize>();
        let extra_width = available_for_cells.saturating_sub(minimum_cells_width);
        let mut widths = minimum_widths
            .iter()
            .enumerate()
            .map(|(index, minimum)| {
                let natural = natural_widths[index];
                let delta = natural.saturating_sub(*minimum);
                let grow = (delta * extra_width)
                    .checked_div(total_grow_potential)
                    .unwrap_or(0);
                minimum + grow
            })
            .collect::<Vec<_>>();
        let allocated = widths.iter().sum::<usize>();
        let mut remaining = available_for_cells.saturating_sub(allocated);
        while remaining > 0 {
            let mut grew = false;
            for (index, width) in widths.iter_mut().enumerate() {
                if remaining == 0 {
                    break;
                }
                if *width < natural_widths[index] {
                    *width += 1;
                    remaining -= 1;
                    grew = true;
                }
            }
            if !grew {
                break;
            }
        }
        widths
    };

    let mut lines = Vec::new();
    let top = column_widths
        .iter()
        .map(|width| "─".repeat(*width))
        .collect::<Vec<_>>()
        .join("─┬─");
    lines.push(theme::foreground(
        "mdCodeBlockBorder",
        &format!("┌─{top}─┐"),
    ));
    let header_cells = rendered_header
        .iter()
        .enumerate()
        .map(|(index, cell)| wrap_text(cell, column_widths[index]))
        .collect::<Vec<_>>();
    let header_lines = header_cells.iter().map(Vec::len).max().unwrap_or(1);
    for line_index in 0..header_lines {
        let parts = header_cells
            .iter()
            .enumerate()
            .map(|(index, cell_lines)| {
                let text = cell_lines.get(line_index).map_or("", String::as_str);
                let padded = format!(
                    "{text}{}",
                    " ".repeat(column_widths[index].saturating_sub(display_width(text)))
                );
                format!("\x1b[1m{padded}\x1b[22m")
            })
            .collect::<Vec<_>>();
        lines.push(format!("│ {} │", parts.join(" │ ")));
    }
    let separator = column_widths
        .iter()
        .map(|width| "─".repeat(*width))
        .collect::<Vec<_>>()
        .join("─┼─");
    lines.push(theme::foreground(
        "mdCodeBlockBorder",
        &format!("├─{separator}─┤"),
    ));
    for (row_index, row) in rendered_rows.iter().enumerate() {
        let cells = row
            .iter()
            .enumerate()
            .map(|(index, cell)| wrap_text(cell, column_widths[index]))
            .collect::<Vec<_>>();
        let row_lines = cells.iter().map(Vec::len).max().unwrap_or(1);
        for line_index in 0..row_lines {
            let parts = cells
                .iter()
                .enumerate()
                .map(|(index, cell_lines)| {
                    let text = cell_lines.get(line_index).map_or("", String::as_str);
                    format!(
                        "{text}{}",
                        " ".repeat(column_widths[index].saturating_sub(display_width(text)))
                    )
                })
                .collect::<Vec<_>>();
            lines.push(format!("│ {} │", parts.join(" │ ")));
        }
        if row_index + 1 < rendered_rows.len() {
            lines.push(theme::foreground(
                "mdCodeBlockBorder",
                &format!("├─{separator}─┤"),
            ));
        }
    }
    let bottom = column_widths
        .iter()
        .map(|width| "─".repeat(*width))
        .collect::<Vec<_>>()
        .join("─┴─");
    lines.push(theme::foreground(
        "mdCodeBlockBorder",
        &format!("└─{bottom}─┘"),
    ));
    lines
}

fn highlight_code_line(line: &str, language: &str, in_block_comment: &mut bool) -> String {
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
        return theme::foreground("mdCodeBlock", line);
    }

    let hash_comments = matches!(
        language,
        "python" | "py" | "bash" | "sh" | "shell" | "zsh" | "toml" | "yaml" | "yml"
    );
    let slash_comments = matches!(
        language,
        "rust" | "rs" | "javascript" | "js" | "jsx" | "typescript" | "ts" | "tsx" | "jsonc" | "go"
    );
    let mut output = String::with_capacity(line.len() + 32);
    let mut cursor = 0;

    while cursor < line.len() {
        let rest = &line[cursor..];
        if *in_block_comment {
            if let Some(end) = rest.find("*/") {
                let token_end = cursor + end + 2;
                append_code_color(&mut output, &line[cursor..token_end], "syntaxComment");
                cursor = token_end;
                *in_block_comment = false;
            } else {
                append_code_color(&mut output, rest, "syntaxComment");
                break;
            }
            continue;
        }

        if (slash_comments && rest.starts_with("//")) || (hash_comments && rest.starts_with('#')) {
            append_code_color(&mut output, rest, "syntaxComment");
            break;
        }

        if slash_comments && rest.starts_with("/*") {
            if let Some(end) = rest[2..].find("*/") {
                let token_end = cursor + 2 + end + 2;
                append_code_color(&mut output, &line[cursor..token_end], "syntaxComment");
                cursor = token_end;
            } else {
                append_code_color(&mut output, rest, "syntaxComment");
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
            append_code_color(&mut output, &line[cursor..end], "syntaxString");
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
            append_code_color(&mut output, &line[cursor..end], "syntaxNumber");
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
            append_code_color(&mut output, token, color);
            cursor = end;
            continue;
        }

        if matches!(
            character,
            '=' | '+' | '-' | '*' | '/' | '%' | '!' | '<' | '>' | '&' | '|' | '^' | '~'
        ) {
            append_code_color(&mut output, &character.to_string(), "syntaxOperator");
        } else if character.is_ascii_punctuation() {
            append_code_color(&mut output, &character.to_string(), "syntaxPunctuation");
        } else {
            append_code_color(&mut output, &character.to_string(), "mdCodeBlock");
        }
        cursor += character.len_utf8();
    }

    output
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

fn append_code_color(output: &mut String, text: &str, token: &str) {
    output.push_str(&theme::foreground(token, text));
}

fn parse_markdown_fence(line: &str) -> Option<(char, usize, &str)> {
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

fn is_closing_fence(line: &str, fence_char: char, minimum_len: usize) -> bool {
    let Some((candidate, length, trailing)) = parse_markdown_fence(line) else {
        return false;
    };
    candidate == fence_char && length >= minimum_len && trailing.is_empty()
}

fn is_partial_closing_fence_prefix(line: &str, fence_char: char, minimum_len: usize) -> bool {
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

const INLINE_BOLD: u16 = 1 << 0;
const INLINE_ITALIC: u16 = 1 << 1;
const INLINE_STRIKETHROUGH: u16 = 1 << 2;
const INLINE_CODE: u16 = 1 << 3;
const INLINE_LINK: u16 = 1 << 4;
const INLINE_HEADING: u16 = 1 << 5;
const INLINE_QUOTE: u16 = 1 << 6;
const INLINE_LINK_URL: u16 = 1 << 7;
const INLINE_TEXT: u16 = 1 << 8;
const INLINE_UNDERLINE: u16 = 1 << 9;

fn render_inline_markdown_with_context(
    text: &str,
    style: u16,
    context: &MarkdownInlineContext<'_>,
) -> String {
    let mut rendered = String::with_capacity(text.len());
    let mut cursor = 0;
    let mut drop_leading_space = false;

    while cursor < text.len() {
        let rest = &text[cursor..];

        if let Some(after) = rest.strip_prefix("<!--") {
            let end = after
                .find("-->")
                .map_or(text.len(), |end| cursor + 4 + end + 3);
            drop_leading_space = cursor == 0
                || text[..cursor]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_whitespace);
            cursor = end;
            continue;
        }

        if rest.starts_with('<')
            && let Some((end, label, href)) = parse_markdown_autolink(text, cursor)
        {
            let rendered_label =
                render_inline_markdown_with_context(label, style | INLINE_LINK, context);
            append_inline_link(&mut rendered, &rendered_label, label, &href, style, context);
            cursor = end;
            drop_leading_space = false;
            continue;
        }

        if rest.starts_with('<')
            && let Some(end) = rest.find('>')
        {
            append_inline_styled_text(&mut rendered, &rest[..=end], style);
            cursor += end + 1;
            drop_leading_space = false;
            continue;
        }

        if (rest.starts_with('$') || rest.starts_with("\\(") || rest.starts_with("\\["))
            && let Some(end) = parse_latex_span(text, cursor)
        {
            append_inline_styled_text(&mut rendered, &text[cursor..end], style);
            cursor = end;
            drop_leading_space = false;
            continue;
        }

        if rest.starts_with('\\')
            && let Some(escaped) = rest[1..].chars().next()
            && is_markdown_escapable(escaped)
        {
            let escaped_text = &rest[1..1 + escaped.len_utf8()];
            append_inline_styled_text(&mut rendered, escaped_text, style);
            cursor += 1 + escaped.len_utf8();
            drop_leading_space = false;
            continue;
        }

        if rest.starts_with('`') {
            let delimiter_len = rest.bytes().take_while(|byte| *byte == b'`').count();
            if let Some((content_start, content_end, end)) =
                find_codespan(text, cursor, delimiter_len)
            {
                let mut content = &text[content_start..content_end];
                if content.starts_with(' ')
                    && content.ends_with(' ')
                    && content.chars().any(|character| character != ' ')
                {
                    content = &content[1..content.len() - 1];
                }
                append_inline_styled_text(&mut rendered, content, style | INLINE_CODE);
                cursor = end;
                drop_leading_space = false;
                continue;
            }
        }

        if rest.starts_with('[')
            && !is_markdown_image_start(text, cursor)
            && let Some((end, label_start, label_end, href)) = parse_markdown_link(text, cursor)
        {
            let label = &text[label_start..label_end];
            let rendered_label =
                render_inline_markdown_with_context(label, style | INLINE_LINK, context);
            append_inline_link(&mut rendered, &rendered_label, label, &href, style, context);
            cursor = end;
            drop_leading_space = false;
            continue;
        }

        if rest.starts_with('[')
            && !is_markdown_image_start(text, cursor)
            && let Some((end, label_start, label_end, reference)) =
                parse_markdown_reference_link(text, cursor)
            && let Some(reference) = context
                .references
                .get(&normalize_reference_label(&reference))
        {
            let label = &text[label_start..label_end];
            let rendered_label =
                render_inline_markdown_with_context(label, style | INLINE_LINK, context);
            append_inline_link(
                &mut rendered,
                &rendered_label,
                label,
                &reference.destination,
                style,
                context,
            );
            cursor = end;
            drop_leading_space = false;
            continue;
        }

        if style & INLINE_LINK == 0
            && let Some((end, label, href)) = parse_markdown_bare_autolink(text, cursor)
        {
            let rendered_label =
                render_inline_markdown_with_context(label, style | INLINE_LINK, context);
            append_inline_link(&mut rendered, &rendered_label, label, &href, style, context);
            cursor = end;
            drop_leading_space = false;
            continue;
        }

        let mut matched = None;
        for (delimiter, added_style) in [
            ("~~", INLINE_STRIKETHROUGH),
            ("**", INLINE_BOLD),
            ("__", INLINE_BOLD),
            ("*", INLINE_ITALIC),
            ("_", INLINE_ITALIC),
        ] {
            if rest.starts_with(delimiter)
                && let Some(end) = find_markdown_closing_delimiter(text, cursor, delimiter)
            {
                let content = &text[cursor + delimiter.len()..end];
                if delimiter == "~~"
                    && (content.is_empty()
                        || content.starts_with(char::is_whitespace)
                        || content.ends_with(char::is_whitespace)
                        || content.ends_with('~'))
                {
                    continue;
                }
                matched = Some((delimiter, added_style, end));
                break;
            }
        }
        if let Some((delimiter, added_style, closing_start)) = matched {
            let content_start = cursor + delimiter.len();
            let content = &text[content_start..closing_start];
            let content =
                render_inline_markdown_with_context(content, style | added_style, context);
            rendered.push_str(&content);
            cursor = closing_start + delimiter.len();
            drop_leading_space = false;
            continue;
        }

        let plain_len = next_inline_special_offset(rest);
        if plain_len > 0 {
            let mut plain = &rest[..plain_len];
            if drop_leading_space && plain.starts_with(char::is_whitespace) {
                plain = plain.trim_start_matches(char::is_whitespace);
            }
            append_inline_styled_text(&mut rendered, plain, style);
            cursor += plain_len;
            drop_leading_space = false;
            continue;
        }

        let grapheme = rest
            .graphemes(true)
            .next()
            .expect("cursor points to a non-empty Markdown suffix");
        append_inline_styled_text(&mut rendered, grapheme, style);
        cursor += grapheme.len();
        drop_leading_space = false;
    }

    if drop_leading_space {
        rendered = trim_line_end_keeping_ansi(&rendered);
    }
    rendered
}

fn next_inline_special_offset(text: &str) -> usize {
    if text.starts_with("http://") || text.starts_with("https://") || text.starts_with("www.") {
        return 0;
    }
    for (index, character) in text.char_indices() {
        if matches!(character, '\\' | '`' | '[' | '*' | '_' | '~' | '<' | '$') {
            return index;
        }
        let tail = &text[index..];
        if tail.starts_with("http://") || tail.starts_with("https://") || tail.starts_with("www.") {
            return index;
        }
    }
    text.len()
}

fn append_inline_link(
    output: &mut String,
    rendered_label: &str,
    label: &str,
    href: &str,
    style: u16,
    context: &MarkdownInlineContext<'_>,
) {
    if context.hyperlinks
        && let Some(target) = terminal_hyperlink_target(href)
    {
        output.push_str("\x1b]8;;");
        output.push_str(target);
        output.push_str("\x1b\\");
        output.push_str(rendered_label);
        output.push_str("\x1b]8;;\x1b\\");
        return;
    }
    output.push_str(rendered_label);
    let comparable_href = href.strip_prefix("mailto:").unwrap_or(href);
    if label != href && label != comparable_href {
        append_inline_styled_text(output, " (", style);
        append_inline_styled_text(output, href, style | INLINE_LINK_URL);
        append_inline_styled_text(output, ")", style);
    }
}

fn parse_latex_span(text: &str, start: usize) -> Option<usize> {
    let rest = &text[start..];
    let (opening, closing) = if rest.starts_with("$$") {
        ("$$", "$$")
    } else if rest.starts_with("\\(") {
        ("\\(", "\\)")
    } else if rest.starts_with("\\[") {
        ("\\[", "\\]")
    } else if rest.starts_with('$')
        && rest
            .chars()
            .nth(1)
            .is_some_and(|character| !character.is_whitespace())
    {
        ("$", "$")
    } else {
        return None;
    };
    let content_start = start + opening.len();
    let closing_offset = text[content_start..].find(closing)?;
    let content = &text[content_start..content_start + closing_offset];
    if content.is_empty() || content.contains('\n') {
        return None;
    }
    Some(content_start + closing_offset + closing.len())
}

fn parse_markdown_autolink(text: &str, start: usize) -> Option<(usize, &str, String)> {
    let rest = &text[start..];
    let rest = rest.strip_prefix('<')?;
    let end = rest.find('>')?;
    let inner = &rest[..end];
    if inner.is_empty() || inner.chars().any(char::is_whitespace) {
        return None;
    }
    if terminal_hyperlink_target(inner).is_some() {
        return Some((start + 1 + end + 1, inner, inner.to_owned()));
    }
    if is_email_address(inner) {
        return Some((start + 1 + end + 1, inner, format!("mailto:{inner}")));
    }
    None
}

fn is_email_address(value: &str) -> bool {
    let Some((local, domain)) = value.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !local.chars().any(char::is_whitespace)
        && domain.contains('.')
        && domain
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '.' | '-'))
}

fn parse_markdown_bare_autolink(text: &str, start: usize) -> Option<(usize, &str, String)> {
    if start > 0 {
        let previous = text[..start].chars().next_back()?;
        if !previous.is_whitespace()
            && !matches!(previous, '(' | '[' | '{' | '<' | '"' | '\'' | ',')
        {
            return None;
        }
    }
    let rest = &text[start..];
    let (prefix_len, href_prefix) = if rest.starts_with("https://") {
        (8, "")
    } else if rest.starts_with("http://") {
        (7, "")
    } else if rest.starts_with("www.") {
        (4, "http://")
    } else {
        return None;
    };
    let mut end = prefix_len;
    for (offset, character) in rest[prefix_len..].char_indices() {
        if character.is_whitespace()
            || matches!(character, '<' | '>' | '"' | '`')
            || is_cjk_break_grapheme(&character.to_string())
        {
            break;
        }
        end = prefix_len + offset + character.len_utf8();
    }
    let raw = &rest[..end];
    let trimmed = trim_autolink_suffix(raw);
    if trimmed.len() <= prefix_len {
        return None;
    }
    let end = start + trimmed.len();
    let label = &text[start..end];
    let href = format!("{href_prefix}{label}");
    Some((end, label, href))
}

fn trim_autolink_suffix(raw: &str) -> &str {
    let mut end = raw.len();
    while let Some(character) = raw[..end].chars().next_back() {
        let trim = match character {
            '.' | ',' | ';' | ':' | '!' | '?' => true,
            ')' => raw[..end].matches(')').count() > raw[..end].matches('(').count(),
            ']' => raw[..end].matches(']').count() > raw[..end].matches('[').count(),
            '}' => raw[..end].matches('}').count() > raw[..end].matches('{').count(),
            _ => false,
        };
        if !trim {
            break;
        }
        end -= character.len_utf8();
    }
    &raw[..end]
}

fn parse_markdown_reference_link(
    text: &str,
    start: usize,
) -> Option<(usize, usize, usize, String)> {
    let label_start = start + 1;
    let label_end = find_markdown_closing_bracket(text, label_start)?;
    let after = &text[label_end + 1..];
    if after.starts_with('(') {
        return None;
    }
    if after.starts_with('[') {
        let reference_end = find_markdown_closing_bracket(text, label_end + 2)?;
        let reference = &text[label_end + 2..reference_end];
        let reference = if reference.is_empty() {
            text[label_start..label_end].to_owned()
        } else {
            reference.to_owned()
        };
        return Some((reference_end + 1, label_start, label_end, reference));
    }
    Some((
        label_end + 1,
        label_start,
        label_end,
        text[label_start..label_end].to_owned(),
    ))
}

fn find_markdown_closing_bracket(text: &str, start: usize) -> Option<usize> {
    let mut cursor = start;
    let mut depth = 0;
    while cursor < text.len() {
        let rest = &text[cursor..];
        if let Some(stripped) = rest.strip_prefix('\\') {
            cursor += 1 + stripped.chars().next().map_or(0, char::len_utf8);
            continue;
        }
        let character = rest
            .chars()
            .next()
            .expect("cursor points to a non-empty Markdown suffix");
        match character {
            '[' => depth += 1,
            ']' => {
                if depth == 0 {
                    return Some(cursor);
                }
                depth -= 1;
            }
            _ => {}
        }
        cursor += character.len_utf8();
    }
    None
}

fn append_inline_styled_text(output: &mut String, text: &str, style: u16) {
    if style == 0 {
        output.push_str(text);
        return;
    }

    let mut parameters = Vec::with_capacity(7);
    let color_token = if style & INLINE_CODE != 0 {
        Some("mdCode")
    } else if style & INLINE_LINK_URL != 0 {
        Some("mdLinkUrl")
    } else if style & INLINE_LINK != 0 {
        Some("mdLink")
    } else if style & INLINE_HEADING != 0 {
        Some("mdHeading")
    } else if style & INLINE_QUOTE != 0 {
        Some("mdQuote")
    } else if style & INLINE_TEXT != 0 {
        Some("text")
    } else {
        None
    };
    if let Some(color_token) = color_token
        && let Some(color) = theme::foreground_parameters(color_token)
    {
        parameters.push(color);
    }
    if style & INLINE_BOLD != 0 {
        parameters.push("1".to_owned());
    }
    if style & INLINE_ITALIC != 0 {
        parameters.push("3".to_owned());
    }
    if style & INLINE_UNDERLINE != 0 {
        parameters.push("4".to_owned());
    }
    if style & INLINE_STRIKETHROUGH != 0 {
        parameters.push("9".to_owned());
    }
    if style & INLINE_LINK != 0 && style & INLINE_UNDERLINE == 0 {
        parameters.push("4".to_owned());
    }
    let start = if parameters.is_empty() {
        String::new()
    } else {
        format!("\x1b[{}m", parameters.join(";"))
    };

    for line in text.split_inclusive('\n') {
        let (line_text, has_newline) = line
            .strip_suffix('\n')
            .map_or((line, false), |line_text| (line_text, true));
        if !line_text.is_empty() {
            if !start.is_empty() {
                output.push_str(&start);
            }
            output.push_str(line_text);
            if !start.is_empty() {
                output.push_str("\x1b[0m");
            }
        }
        if has_newline {
            output.push('\n');
        }
    }
}

fn is_markdown_escapable(character: char) -> bool {
    character.is_ascii_punctuation()
}

fn find_codespan(text: &str, start: usize, delimiter_len: usize) -> Option<(usize, usize, usize)> {
    let content_start = start + delimiter_len;
    let mut cursor = content_start;
    while cursor < text.len() {
        let relative = text[cursor..].find('`')?;
        let candidate = cursor + relative;
        let run_len = text[candidate..]
            .bytes()
            .take_while(|byte| *byte == b'`')
            .count();
        if run_len == delimiter_len {
            return Some((content_start, candidate, candidate + delimiter_len));
        }
        cursor = candidate + run_len;
    }
    None
}

fn find_markdown_closing_delimiter(text: &str, start: usize, delimiter: &str) -> Option<usize> {
    if is_escaped_markdown_position(text, start) {
        return None;
    }
    let delimiter_char = delimiter.chars().next()?;
    let opener_end = start + delimiter.len();
    let opening_next = text[opener_end..].chars().next()?;
    if opening_next.is_whitespace()
        || (delimiter_char == '_'
            && text[..start]
                .chars()
                .next_back()
                .is_some_and(char::is_alphanumeric))
    {
        return None;
    }

    let mut cursor = opener_end;
    while cursor < text.len() {
        let character = text[cursor..].chars().next()?;
        if character == '\\' {
            cursor += character.len_utf8();
            if let Some(escaped) = text[cursor..].chars().next() {
                cursor += escaped.len_utf8();
            }
            continue;
        }

        if character == '`' {
            let code_delimiter_len = text[cursor..]
                .bytes()
                .take_while(|byte| *byte == b'`')
                .count();
            if let Some((_, _, end)) = find_codespan(text, cursor, code_delimiter_len) {
                cursor = end;
            } else {
                cursor += code_delimiter_len;
            }
            continue;
        }

        if character == '['
            && !is_markdown_image_start(text, cursor)
            && let Some((end, _, _, _)) = parse_markdown_link(text, cursor)
        {
            cursor = end;
            continue;
        }

        if character == delimiter_char {
            let run_len = text[cursor..]
                .chars()
                .take_while(|character| *character == delimiter_char)
                .map(char::len_utf8)
                .sum::<usize>();
            if run_len >= delimiter.len() {
                if delimiter.len() == 1 && run_len > 1 {
                    cursor += run_len;
                    continue;
                }
                let close_start = if run_len > delimiter.len() {
                    cursor + run_len - delimiter.len()
                } else {
                    cursor
                };
                let preceding = text[..close_start].chars().next_back();
                let following = text[close_start + delimiter.len()..].chars().next();
                let invalid_underscore_boundary =
                    delimiter_char == '_' && following.is_some_and(char::is_alphanumeric);
                if close_start > opener_end
                    && preceding.is_some_and(|character| !character.is_whitespace())
                    && !invalid_underscore_boundary
                {
                    return Some(close_start);
                }
                cursor += run_len;
                continue;
            }
        }

        cursor += character.len_utf8();
    }
    None
}

fn is_escaped_markdown_position(text: &str, position: usize) -> bool {
    text[..position]
        .chars()
        .rev()
        .take_while(|character| *character == '\\')
        .count()
        % 2
        == 1
}

fn is_markdown_image_start(text: &str, bracket_start: usize) -> bool {
    bracket_start > 0
        && text[..bracket_start].ends_with('!')
        && !is_escaped_markdown_position(text, bracket_start - 1)
}

fn parse_markdown_link(text: &str, start: usize) -> Option<(usize, usize, usize, String)> {
    let mut cursor = start + 1;
    let mut bracket_depth = 1usize;
    let mut label_end = None;
    while cursor < text.len() {
        let character = text[cursor..].chars().next()?;
        if character == '\\' {
            cursor += character.len_utf8();
            if let Some(escaped) = text[cursor..].chars().next() {
                cursor += escaped.len_utf8();
            }
            continue;
        }
        match character {
            '[' => bracket_depth += 1,
            ']' => {
                bracket_depth -= 1;
                if bracket_depth == 0 {
                    label_end = Some(cursor);
                    break;
                }
            }
            '\n' => return None,
            _ => {}
        }
        cursor += character.len_utf8();
    }
    let label_end = label_end?;
    if text[label_end..].chars().next()? != ']' || !text[label_end + 1..].starts_with('(') {
        return None;
    }

    let destination_start = label_end + 2;
    cursor = destination_start;
    let mut paren_depth = 1usize;
    let mut destination_end = None;
    while cursor < text.len() {
        let character = text[cursor..].chars().next()?;
        if character == '\\' {
            cursor += character.len_utf8();
            if let Some(escaped) = text[cursor..].chars().next() {
                cursor += escaped.len_utf8();
            }
            continue;
        }
        match character {
            '(' => paren_depth += 1,
            ')' => {
                paren_depth -= 1;
                if paren_depth == 0 {
                    destination_end = Some(cursor);
                    break;
                }
            }
            '\n' => return None,
            _ => {}
        }
        cursor += character.len_utf8();
    }
    let destination_end = destination_end?;
    let raw_destination = text[destination_start..destination_end].trim();
    let destination = if let Some(angled) = raw_destination.strip_prefix('<') {
        let close = angled.find('>')?;
        &angled[..close]
    } else {
        let mut url_end = raw_destination.len();
        let mut nested_parens = 0usize;
        for (index, character) in raw_destination.char_indices() {
            match character {
                '(' => nested_parens += 1,
                ')' if nested_parens > 0 => nested_parens -= 1,
                character if character.is_whitespace() && nested_parens == 0 => {
                    url_end = index;
                    break;
                }
                _ => {}
            }
        }
        &raw_destination[..url_end]
    };
    let href = unescape_markdown(destination.trim());
    if href.is_empty() {
        return None;
    }

    Some((destination_end + 1, start + 1, label_end, href))
}

fn unescape_markdown(text: &str) -> String {
    let mut unescaped = String::with_capacity(text.len());
    let mut cursor = 0;
    while cursor < text.len() {
        let character = text[cursor..]
            .chars()
            .next()
            .expect("cursor points to a non-empty Markdown suffix");
        if character == '\\'
            && let Some(escaped) = text[cursor + 1..].chars().next()
            && is_markdown_escapable(escaped)
        {
            unescaped.push(escaped);
            cursor += 1 + escaped.len_utf8();
        } else {
            unescaped.push(character);
            cursor += character.len_utf8();
        }
    }
    unescaped
}

fn markdown_heading(line: &str) -> Option<(usize, &str)> {
    let indentation = line.bytes().take_while(|byte| *byte == b' ').count();
    if indentation > 3 {
        return None;
    }
    let rest = line.get(indentation..)?;
    let level = rest.bytes().take_while(|byte| *byte == b'#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let suffix = rest.get(level..)?;
    if suffix
        .chars()
        .next()
        .is_some_and(|character| !character.is_whitespace())
    {
        return None;
    }
    Some((level, suffix.trim()))
}

fn is_markdown_rule(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.len() < 3 {
        return false;
    }
    let Some(marker) = trimmed.chars().next() else {
        return false;
    };
    matches!(marker, '-' | '*' | '_') && trimmed.chars().all(|character| character == marker)
}
