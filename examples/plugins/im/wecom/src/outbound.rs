//! WeCom message payloads built from the bridge's CommonMark documents.

use serde_json::{Value, json};

/// One WeCom application message body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MessageBody {
    Text(String),
    Markdown(String),
}

impl MessageBody {
    /// Pick the message type for a bridge document. Formatted content keeps
    /// WeCom-compatible Markdown (without raw `_italic_` emphasis markers that
    /// WeCom does not render); plain content is sent as text with residual
    /// Markdown syntax removed.
    pub fn from_markdown(markdown: &str) -> Self {
        if has_markdown(markdown) {
            Self::Markdown(normalize_wecom_markdown(markdown))
        } else {
            let stripped = strip_markdown(markdown);
            if stripped.is_empty() && !markdown.trim().is_empty() {
                Self::Text(markdown.trim().to_owned())
            } else {
                Self::Text(stripped)
            }
        }
    }

    pub fn msg_type(&self) -> &'static str {
        match self {
            Self::Text(_) => "text",
            Self::Markdown(_) => "markdown",
        }
    }

    pub fn content(&self) -> &str {
        match self {
            Self::Text(content) | Self::Markdown(content) => content,
        }
    }
}

/// Build the JSON body of `POST /cgi-bin/message/send`.
pub fn send_payload(agent_id: i64, to_user: &str, body: &MessageBody) -> Value {
    let mut payload = json!({
        "touser": to_user,
        "msgtype": body.msg_type(),
        "agentid": agent_id,
    });
    payload[body.msg_type()] = json!({ "content": body.content() });
    payload
}

fn has_markdown(text: &str) -> bool {
    if text.contains("**")
        || text.contains("__")
        || text.contains("~~")
        || text.contains('`')
        || text.contains("](")
    {
        return true;
    }
    text.lines().any(|line| {
        let line = line.trim_start();
        heading(line).is_some()
            || line.starts_with("- ")
            || line.starts_with("* ")
            || line.starts_with("> ")
            || numbered_list(line).is_some()
    })
}

fn strip_markdown(markdown: &str) -> String {
    let mut lines = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    for line in markdown.lines() {
        let trimmed = line.trim_start();
        if let Some((marker, open_len)) = fence {
            if is_closing_fence(trimmed, marker, open_len) {
                fence = None;
            } else {
                lines.push(line.to_owned());
            }
            continue;
        }
        if let Some(opened) = opening_fence(trimmed) {
            fence = Some(opened);
            continue;
        }
        let content = strip_inline(strip_line(trimmed));
        if !content.is_empty() {
            lines.push(content);
        }
    }
    lines.join("\n")
}

/// Remove single-underscore emphasis markers (`_thinking…_`) that WeCom's
/// markdown dialect renders verbatim, while leaving code blocks, inline code,
/// links, and intraword underscores (`snake_case`) intact.
fn normalize_wecom_markdown(markdown: &str) -> String {
    let mut lines = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    for line in markdown.lines() {
        let trimmed = line.trim_start();
        if let Some((marker, open_len)) = fence {
            if is_closing_fence(trimmed, marker, open_len) {
                fence = None;
            }
            lines.push(line.to_owned());
            continue;
        }
        if let Some(opened) = opening_fence(trimmed) {
            fence = Some(opened);
            lines.push(line.to_owned());
            continue;
        }
        lines.push(strip_italic_underscores_preserving_code_and_links(line));
    }
    lines.join("\n")
}

fn opening_fence(trimmed: &str) -> Option<(char, usize)> {
    let first = trimmed.chars().next()?;
    if !matches!(first, '`' | '~') {
        return None;
    }
    let count = trimmed.chars().take_while(|ch| *ch == first).count();
    if count < 3 {
        return None;
    }
    let rest = &trimmed[count..];
    if first == '`' && rest.contains('`') {
        return None;
    }
    Some((first, count))
}

fn is_closing_fence(trimmed: &str, marker: char, open_len: usize) -> bool {
    let trimmed = trimmed.trim();
    let count = trimmed.chars().count();
    count >= open_len && trimmed.chars().all(|ch| ch == marker)
}

fn strip_line(line: &str) -> &str {
    let mut text = line;
    if let Some(rest) = heading(text) {
        text = rest;
    }
    if let Some(rest) = text
        .strip_prefix("> ")
        .or_else(|| text.strip_prefix("- "))
        .or_else(|| text.strip_prefix("* "))
        .or_else(|| text.strip_prefix("+ "))
    {
        text = rest;
    }
    if let Some(rest) = numbered_list(text) {
        text = rest;
    }
    if is_rule(text) { "" } else { text }
}

fn heading(line: &str) -> Option<&str> {
    let rest = line.strip_prefix('#')?.trim_start_matches('#');
    (rest.is_empty() || rest.starts_with(' ')).then(|| rest.trim_start())
}

fn numbered_list(line: &str) -> Option<&str> {
    let (number, rest) = line.split_once(". ")?;
    (!number.is_empty() && number.chars().all(|digit| digit.is_ascii_digit())).then_some(rest)
}

fn is_rule(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.len() >= 3
        && (trimmed.chars().all(|character| character == '-')
            || trimmed.chars().all(|character| character == '*')
            || trimmed.chars().all(|character| character == '_'))
}

fn strip_inline(text: &str) -> String {
    let mut text = strip_links(text);
    for marker in ["**", "__", "~~", "`"] {
        text = text.replace(marker, "");
    }
    text = strip_italic_underscores(&text);
    text = strip_italic_asterisks(&text);
    text.trim().to_owned()
}

/// Strip single-asterisk CommonMark emphasis (`*text*`) without deleting
/// literal spacing-delimited operators such as `2 * 3 * 4`.
fn strip_italic_asterisks(input: &str) -> String {
    let chars: Vec<(usize, char)> = input.char_indices().collect();
    let mut out = String::with_capacity(input.len());
    let mut index = 0usize;
    while index < chars.len() {
        let (_, ch) = chars[index];
        if ch == '*'
            && chars
                .get(index + 1)
                .is_some_and(|(_, next)| !next.is_whitespace() && *next != '*')
            && let Some(close) = find_asterisk_close(&chars, index + 1)
        {
            let inner_start = chars[index + 1].0;
            let inner_end = chars[close].0;
            out.push_str(&input[inner_start..inner_end]);
            index = close + 1;
            continue;
        }
        out.push(ch);
        index += 1;
    }
    out
}

fn find_asterisk_close(chars: &[(usize, char)], start: usize) -> Option<usize> {
    let mut index = start;
    while index < chars.len() {
        let (_, ch) = chars[index];
        if ch == '\n' {
            return None;
        }
        if ch == '*'
            && index > start
            && !chars[index - 1].1.is_whitespace()
            && chars[index - 1].1 != '*'
        {
            return Some(index);
        }
        index += 1;
    }
    None
}

/// Strip single-underscore CommonMark emphasis (`_text_`) without touching
/// intraword underscores like `snake_case_name`.
fn strip_italic_underscores(input: &str) -> String {
    let chars: Vec<(usize, char)> = input.char_indices().collect();
    let mut out = String::with_capacity(input.len());
    let mut index = 0usize;
    while index < chars.len() {
        let (_, ch) = chars[index];
        if ch == '_'
            && is_italic_open(&chars, index)
            && let Some(close) = find_italic_close(&chars, index + 1)
        {
            let inner_start = chars[index + 1].0;
            let inner_end = chars[close].0;
            out.push_str(&input[inner_start..inner_end]);
            index = close + 1;
            continue;
        }
        out.push(ch);
        index += 1;
    }
    out
}

/// Strip single-underscore emphasis outside inline code spans (`` `...` ``)
/// and markdown link targets (`[label](url)`).
fn strip_italic_underscores_preserving_code_and_links(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while !rest.is_empty() {
        let next_tick = rest.find('`');
        let next_link = rest.find("](");
        let handle_tick = match (next_tick, next_link) {
            (Some(tick), None) => Some(tick),
            (Some(tick), Some(link)) if tick < link => Some(tick),
            _ => None,
        };
        if let Some(tick) = handle_tick {
            out.push_str(&strip_italic_underscores(&rest[..tick]));
            let after = &rest[tick..];
            let ticks = after.bytes().take_while(|b| *b == b'`').count();
            let delim = &after[..ticks];
            let body = &after[ticks..];
            if let Some(end) = find_exact_backtick_run(body, ticks) {
                let span_end = ticks + end + ticks;
                out.push_str(&after[..span_end]);
                rest = &after[span_end..];
            } else {
                out.push_str(delim);
                rest = body;
            }
        } else if let Some(mid) = next_link {
            // Process the text up to `](` and keep `(url)` verbatim.
            out.push_str(&strip_italic_underscores(&rest[..mid]));
            let after_mid = &rest[mid + 2..];
            if let Some(url_end) = after_mid.find(')') {
                out.push_str("](");
                out.push_str(&after_mid[..=url_end]);
                rest = &after_mid[url_end + 1..];
            } else {
                out.push_str("](");
                rest = after_mid;
            }
        } else {
            out.push_str(&strip_italic_underscores(rest));
            break;
        }
    }
    out
}

fn find_exact_backtick_run(body: &str, length: usize) -> Option<usize> {
    let bytes = body.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] != b'`' {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len() && bytes[index] == b'`' {
            index += 1;
        }
        if index - start == length {
            return Some(start);
        }
    }
    None
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn is_italic_open(chars: &[(usize, char)], index: usize) -> bool {
    let prev_ok = index == 0 || !is_word_char(chars[index - 1].1);
    let next_ok = chars
        .get(index + 1)
        .is_some_and(|(_, next)| !next.is_whitespace() && *next != '_');
    prev_ok && next_ok
}

fn find_italic_close(chars: &[(usize, char)], start: usize) -> Option<usize> {
    let mut index = start;
    while index < chars.len() {
        let (_, ch) = chars[index];
        if ch == '\n' {
            return None;
        }
        if ch == '_' {
            let prev_ok =
                index > start && !chars[index - 1].1.is_whitespace() && chars[index - 1].1 != '_';
            let next_ok = chars
                .get(index + 1)
                .is_none_or(|(_, next)| !is_word_char(*next));
            if prev_ok && next_ok {
                return Some(index);
            }
        }
        index += 1;
    }
    None
}

fn strip_links(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find('[') {
        let image = start > 0 && rest.as_bytes()[start - 1] == b'!';
        let prefix_end = if image { start - 1 } else { start };
        output.push_str(&rest[..prefix_end]);
        let after = &rest[start + 1..];
        let Some(label_end) = after.find("](") else {
            if image {
                output.push('!');
            }
            output.push('[');
            rest = after;
            continue;
        };
        let Some(url_end) = after[label_end + 2..].find(')') else {
            if image {
                output.push('!');
            }
            output.push('[');
            rest = after;
            continue;
        };
        output.push_str(&after[..label_end]);
        let url = &after[label_end + 2..label_end + 2 + url_end];
        if !url.is_empty() {
            output.push_str(" (");
            output.push_str(url);
            output.push(')');
        }
        rest = &after[label_end + 2 + url_end + 1..];
    }
    output.push_str(rest);
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_messages_use_the_text_type() {
        let body = MessageBody::from_markdown("hello there");
        assert_eq!(body, MessageBody::Text("hello there".into()));
        let payload = send_payload(42, "user1", &body);
        assert_eq!(payload["msgtype"], "text");
        assert_eq!(payload["text"]["content"], "hello there");
        assert_eq!(payload["touser"], "user1");
        assert_eq!(payload["agentid"], 42);
        assert!(payload.get("markdown").is_none());
    }

    #[test]
    fn formatted_messages_use_the_markdown_type() {
        let body = MessageBody::from_markdown("**bold**");
        assert_eq!(body, MessageBody::Markdown("**bold**".into()));
        let payload = send_payload(42, "user1", &body);
        assert_eq!(payload["msgtype"], "markdown");
        assert_eq!(payload["markdown"]["content"], "**bold**");
        assert!(payload.get("text").is_none());
    }

    #[test]
    fn text_delivery_keeps_lone_asterisks_and_hashtags() {
        assert_eq!(strip_markdown("2 * 3 = 6"), "2 * 3 = 6");
        assert_eq!(strip_markdown("#hashtag"), "#hashtag");
    }

    #[test]
    fn strips_markdown_syntax_for_text_delivery() {
        let markdown =
            "## Title\n\n**bold** and `code`\n- item\n[link](https://example.com)\n> quoted";
        assert_eq!(
            strip_markdown(markdown),
            "Title\nbold and code\nitem\nlink (https://example.com)\nquoted"
        );
    }

    #[test]
    fn italic_underscores_do_not_leak_in_text_or_wecom_markdown() {
        assert_eq!(
            MessageBody::from_markdown("_thinking…_"),
            MessageBody::Text("thinking…".into())
        );
        assert_eq!(
            MessageBody::from_markdown("_run failed: boom_"),
            MessageBody::Text("run failed: boom".into())
        );
        assert_eq!(
            MessageBody::from_markdown("snake_case_name stays intact"),
            MessageBody::Text("snake_case_name stays intact".into())
        );
        assert_eq!(
            MessageBody::from_markdown("_thinking…_\n\n- read · done"),
            MessageBody::Markdown("thinking…\n\n- read · done".into())
        );
        assert_eq!(
            MessageBody::from_markdown(
                "**status** `_keep_` [doc](https://example.com/_path_) _resolved_"
            ),
            MessageBody::Markdown(
                "**status** `_keep_` [doc](https://example.com/_path_) resolved".into()
            )
        );
    }

    #[test]
    fn plain_text_preserves_math_bangs_rules_and_double_backtick_spans() {
        assert_eq!(strip_markdown("2 * 3 * 4 = 24"), "2 * 3 * 4 = 24");
        assert_eq!(
            strip_markdown("*italic* and 2 * 3 * 4"),
            "italic and 2 * 3 * 4"
        );
        assert_eq!(strip_markdown("![unmatched"), "![unmatched");
        assert_eq!(
            MessageBody::from_markdown("---"),
            MessageBody::Text("---".into())
        );
        assert_eq!(
            MessageBody::from_markdown("``a ` _keep_ `` _italic_"),
            MessageBody::Markdown("``a ` _keep_ `` italic".into())
        );
    }
}
