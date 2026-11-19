//! Conversion from canonical CommonMark to the Telegram HTML dialect.
//!
//! Telegram accepts a small HTML subset. Everything that subset does not cover
//! is rendered as escaped text so the message never fails to parse.

/// Render canonical markdown as Telegram-safe HTML.
pub fn markdown_to_html(markdown: &str) -> String {
    let mut rendered = Vec::new();
    let mut fence: Option<Vec<&str>> = None;
    for line in markdown.split('\n') {
        if line.trim_start().starts_with("```") {
            match fence.take() {
                Some(code) => rendered.push(preformatted(&code)),
                None => fence = Some(Vec::new()),
            }
            continue;
        }
        match &mut fence {
            Some(code) => code.push(line),
            None => rendered.push(render_inline(line)),
        }
    }
    if let Some(code) = fence {
        rendered.push(preformatted(&code));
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
            '`' => match find_char(&chars, index + 1, '`') {
                Some(end) => {
                    out.push_str("<code>");
                    out.push_str(&escape_html(&collect(&chars, index + 1, end)));
                    out.push_str("</code>");
                    index = end + 1;
                }
                None => {
                    push_escaped(&mut out, character);
                    index += 1;
                }
            },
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

fn find_char(chars: &[char], from: usize, needle: char) -> Option<usize> {
    (from..chars.len()).find(|index| chars[*index] == needle)
}

fn find_pair(chars: &[char], from: usize, needle: char) -> Option<usize> {
    (from..chars.len().saturating_sub(1))
        .find(|index| chars[*index] == needle && chars[index + 1] == needle)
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
}
