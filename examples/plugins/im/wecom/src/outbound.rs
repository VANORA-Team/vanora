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
    /// its Markdown; plain content is sent as text with any residual Markdown
    /// syntax removed.
    pub fn from_markdown(markdown: &str) -> Self {
        if has_markdown(markdown) {
            Self::Markdown(markdown.to_owned())
        } else {
            Self::Text(strip_markdown(markdown))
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
    let mut fenced = false;
    for line in markdown.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            lines.push(line.to_owned());
            continue;
        }
        let content = strip_inline(strip_line(trimmed));
        if !content.is_empty() {
            lines.push(content);
        }
    }
    lines.join("\n")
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
    if text.matches('*').count() >= 2 {
        text = text.replace('*', "");
    }
    text.trim().to_owned()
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
            output.push('[');
            rest = after;
            continue;
        };
        let Some(url_end) = after[label_end + 2..].find(')') else {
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
}
