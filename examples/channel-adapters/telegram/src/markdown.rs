//! Conversion from canonical CommonMark to the Telegram HTML dialect.
//!
//! Telegram accepts a small HTML subset. Everything that subset does not cover
//! is rendered as escaped text so the message never fails to parse.

struct OpenFence<'a> {
    marker: char,
    len: usize,
    lines: Vec<&'a str>,
}

fn strip_fence_indent(line: &str) -> &str {
    let mut trimmed = line;
    for _ in 0..3 {
        if let Some(rest) = trimmed.strip_prefix(' ') {
            trimmed = rest;
        } else {
            break;
        }
    }
    trimmed
}

fn parse_opening_fence(line: &str) -> Option<(char, usize)> {
    let trimmed = strip_fence_indent(line);
    let marker = trimmed.chars().next()?;
    if marker != '`' && marker != '~' {
        return None;
    }
    let len = trimmed.chars().take_while(|&ch| ch == marker).count();
    if len < 3 {
        return None;
    }
    let info = &trimmed[len..];
    // CommonMark forbids backticks in the info string of a backtick code fence,
    // which prevents inline triple-backtick spans from opening a fenced block.
    if marker == '`' && info.contains('`') {
        return None;
    }
    Some((marker, len))
}

fn is_closing_fence(line: &str, marker: char, open_len: usize) -> bool {
    let trimmed = strip_fence_indent(line);
    let len = trimmed.chars().take_while(|&ch| ch == marker).count();
    len >= open_len && trimmed[len..].chars().all(|ch| matches!(ch, ' ' | '\t'))
}

/// Render canonical markdown as Telegram-safe HTML.
pub fn markdown_to_html(markdown: &str) -> String {
    let mut rendered = Vec::new();
    let mut fence: Option<OpenFence<'_>> = None;
    for raw_line in markdown.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some(active) = &mut fence {
            if is_closing_fence(line, active.marker, active.len) {
                let code = std::mem::take(&mut active.lines);
                fence = None;
                rendered.push(preformatted(&code));
            } else {
                active.lines.push(line);
            }
            continue;
        }
        if let Some((marker, len)) = parse_opening_fence(line) {
            fence = Some(OpenFence {
                marker,
                len,
                lines: Vec::new(),
            });
            continue;
        }
        rendered.push(render_inline(line));
    }
    if let Some(active) = fence {
        rendered.push(preformatted(&active.lines));
    }
    rendered.join("\n")
}

fn preformatted(lines: &[&str]) -> String {
    format!("<pre>{}</pre>", escape_html(&lines.join("\n")))
}

fn render_inline(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < chars.len() {
        let character = chars[index];
        match character {
            '\\' if index + 1 < chars.len() && chars[index + 1].is_ascii_punctuation() => {
                push_escaped(&mut out, chars[index + 1]);
                index += 2;
            }
            '`' => {
                let ticks = chars[index..].iter().take_while(|&&ch| ch == '`').count();
                if let Some(end) = find_backtick_run(&chars, index + ticks, ticks) {
                    let raw = collect(&chars, index + ticks, end);
                    let content = if raw.len() >= 2
                        && raw.starts_with(' ')
                        && raw.ends_with(' ')
                        && raw.chars().any(|ch| ch != ' ')
                    {
                        &raw[1..raw.len() - 1]
                    } else {
                        raw.as_str()
                    };
                    out.push_str("<code>");
                    out.push_str(&escape_html(content));
                    out.push_str("</code>");
                    index = end + ticks;
                } else {
                    for _ in 0..ticks {
                        push_escaped(&mut out, '`');
                    }
                    index += ticks;
                }
            }
            '*' | '_' => {
                if character == '_' && is_intraword(&chars, index) {
                    push_escaped(&mut out, character);
                    index += 1;
                    continue;
                }
                let bold = index + 1 < chars.len() && chars[index + 1] == character;
                if bold && let Some(end) = find_pair(&chars, index + 2, character) {
                    out.push_str("<b>");
                    out.push_str(&render_inline(&collect(&chars, index + 2, end)));
                    out.push_str("</b>");
                    index = end + 2;
                    continue;
                }
                match find_char(&chars, index + 1, character) {
                    Some(end) if end > index + 1 => {
                        out.push_str("<i>");
                        out.push_str(&render_inline(&collect(&chars, index + 1, end)));
                        out.push_str("</i>");
                        index = end + 1;
                    }
                    _ => {
                        push_escaped(&mut out, character);
                        index += 1;
                    }
                }
            }
            '[' => match parse_link(&chars, index) {
                Some((label, url, end)) => {
                    out.push_str("<a href=\"");
                    out.push_str(&escape_html(&url));
                    out.push_str("\">");
                    out.push_str(&render_inline(&label));
                    out.push_str("</a>");
                    index = end;
                }
                None => {
                    push_escaped(&mut out, character);
                    index += 1;
                }
            },
            _ => {
                push_escaped(&mut out, character);
                index += 1;
            }
        }
    }
    out
}

fn collect(chars: &[char], start: usize, end: usize) -> String {
    chars[start..end].iter().collect()
}

fn skip_escaped_or_code(chars: &[char], index: usize) -> Option<usize> {
    match chars[index] {
        '\\' if index + 1 < chars.len() && chars[index + 1].is_ascii_punctuation() => {
            Some(index + 2)
        }
        '`' => {
            let ticks = chars[index..].iter().take_while(|&&ch| ch == '`').count();
            if let Some(end) = find_backtick_run(chars, index + ticks, ticks) {
                Some(end + ticks)
            } else {
                Some(index + ticks)
            }
        }
        _ => None,
    }
}

fn find_char(chars: &[char], mut from: usize, needle: char) -> Option<usize> {
    while from < chars.len() {
        if let Some(next) = skip_escaped_or_code(chars, from) {
            from = next;
            continue;
        }
        if chars[from] == needle {
            return Some(from);
        }
        from += 1;
    }
    None
}

fn find_backtick_run(chars: &[char], mut from: usize, length: usize) -> Option<usize> {
    while from < chars.len() {
        if chars[from] != '`' {
            from += 1;
            continue;
        }
        let run = chars[from..].iter().take_while(|&&ch| ch == '`').count();
        if run == length {
            return Some(from);
        }
        from += run;
    }
    None
}

fn find_pair(chars: &[char], mut from: usize, needle: char) -> Option<usize> {
    while from + 1 < chars.len() {
        if let Some(next) = skip_escaped_or_code(chars, from) {
            from = next;
            continue;
        }
        if chars[from] == needle && chars[from + 1] == needle {
            return Some(from);
        }
        from += 1;
    }
    None
}

fn is_intraword(chars: &[char], index: usize) -> bool {
    let before = index.checked_sub(1).and_then(|index| chars.get(index));
    let after = chars.get(index + 1);
    before.is_some_and(|character| character.is_alphanumeric())
        && after.is_some_and(|character| character.is_alphanumeric())
}

fn parse_link(chars: &[char], start: usize) -> Option<(String, String, usize)> {
    let label_end = find_char(chars, start + 1, ']')?;
    if chars.get(label_end + 1) != Some(&'(') {
        return None;
    }
    let url_end = find_char(chars, label_end + 2, ')')?;
    let url = collect(chars, label_end + 2, url_end);
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return None;
    }
    Some((collect(chars, start + 1, label_end), url, url_end + 1))
}

fn escape_html(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        push_escaped(&mut escaped, character);
    }
    escaped
}

fn push_escaped(out: &mut String, character: char) {
    match character {
        '&' => out.push_str("&amp;"),
        '<' => out.push_str("&lt;"),
        '>' => out.push_str("&gt;"),
        '"' => out.push_str("&quot;"),
        _ => out.push(character),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_html_metacharacters() {
        assert_eq!(
            markdown_to_html("a < b & c > \"d\""),
            "a &lt; b &amp; c &gt; &quot;d&quot;"
        );
    }

    #[test]
    fn renders_the_supported_inline_markup() {
        assert_eq!(
            markdown_to_html("**bold** and *italic* and _also_ and `a<b`"),
            "<b>bold</b> and <i>italic</i> and <i>also</i> and <code>a&lt;b</code>"
        );
        assert_eq!(
            markdown_to_html("__strong__"),
            "<b>strong</b>",
            "underscore emphasis is a marker too"
        );
    }

    #[test]
    fn renders_links_and_escapes_their_parts() {
        assert_eq!(
            markdown_to_html("[docs](https://example.com/a?x=1&y=2)"),
            "<a href=\"https://example.com/a?x=1&amp;y=2\">docs</a>"
        );
        assert_eq!(
            markdown_to_html("[*docs*](https://example.com)"),
            "<a href=\"https://example.com\"><i>docs</i></a>"
        );
    }

    #[test]
    fn leaves_unsafe_and_malformed_links_as_text() {
        assert_eq!(
            markdown_to_html("[click](javascript:alert(1))"),
            "[click](javascript:alert(1))"
        );
        assert_eq!(markdown_to_html("[open]"), "[open]");
    }

    #[test]
    fn renders_fenced_code_as_pre_without_nested_markup() {
        assert_eq!(
            markdown_to_html("```\nfn main() { a < b; }\n**not bold**\n```"),
            "<pre>fn main() { a &lt; b; }\n**not bold**</pre>"
        );
    }

    #[test]
    fn keeps_text_around_a_fenced_block() {
        assert_eq!(
            markdown_to_html("before\n```\ncode\n```\nafter"),
            "before\n<pre>code</pre>\nafter"
        );
    }

    #[test]
    fn leaves_snake_case_and_unbalanced_markers_alone() {
        assert_eq!(markdown_to_html("snake_case_name"), "snake_case_name");
        assert_eq!(markdown_to_html("**open"), "**open");
        assert_eq!(markdown_to_html("a `b"), "a `b");
    }

    #[test]
    fn does_not_emit_tags_telegram_cannot_parse() {
        let html = markdown_to_html("# Heading\n\n- item\n\n> quote\n\n~~strike~~");
        for unsupported in ["<h1", "<ul", "<li", "<blockquote", "<del", "<s>"] {
            assert!(!html.contains(unsupported), "{html} contains {unsupported}");
        }
        assert_eq!(html, "# Heading\n\n- item\n\n&gt; quote\n\n~~strike~~");
    }

    #[test]
    fn escapes_backslash_escaped_punctuation() {
        assert_eq!(markdown_to_html(r"\*not italic\*"), "*not italic*");
    }

    #[test]
    fn handles_longer_backtick_fences_tilde_fences_and_multi_backtick_inline_code() {
        assert_eq!(
            markdown_to_html("````markdown\n```\n**literal**\n```\n````"),
            "<pre>```\n**literal**\n```</pre>"
        );
        assert_eq!(
            markdown_to_html("~~~rust\nlet x = a < b;\n~~~"),
            "<pre>let x = a &lt; b;</pre>"
        );
        assert_eq!(
            markdown_to_html("```inline``` **bold**"),
            "<code>inline</code> <b>bold</b>"
        );
        assert_eq!(
            markdown_to_html("Run `` cmd `arg` `` now"),
            "Run <code>cmd `arg`</code> now"
        );
        assert_eq!(
            markdown_to_html("Run ``cmd `arg` `` now"),
            "Run <code>cmd `arg` </code> now"
        );
        assert_eq!(markdown_to_html("unclosed `` ticks"), "unclosed `` ticks");
    }

    #[test]
    fn handles_crlf_fences_and_skips_code_or_escapes_in_inline_spans() {
        assert_eq!(
            markdown_to_html("```rust\r\nlet x = 1;\r\n```\r\n**ok**"),
            "<pre>let x = 1;</pre>\n<b>ok</b>"
        );
        assert_eq!(
            markdown_to_html("**bold `a**b` end**"),
            "<b>bold <code>a**b</code> end</b>"
        );
        assert_eq!(
            markdown_to_html(r"*a \* b* and [`]` link](https://example.com)"),
            "<i>a * b</i> and <a href=\"https://example.com\"><code>]</code> link</a>"
        );
    }
}
