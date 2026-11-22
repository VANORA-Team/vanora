//! Field extraction for WeCom callback XML.
//!
//! A WeCom callback body is one root element (`<xml>`) whose children carry
//! text or CDATA values. Only those top-level children are fields: markup
//! inside a CDATA section or a nested element never stands in for one, so user
//! text cannot forge `MsgId`, `AgentID`, or any other field.

/// The top-level child elements of one WeCom XML document.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Fields {
    entries: Vec<(String, String)>,
}

impl Fields {
    /// Parse a document. Returns `None` when it is not well formed or when a
    /// top-level element appears twice, which WeCom never sends.
    pub fn parse(xml: &str) -> Option<Self> {
        let xml = xml.strip_prefix('\u{feff}').unwrap_or(xml);
        Parser { input: xml, pos: 0 }.document()
    }

    /// The value of the top-level element `name`.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// One piece of markup or character data.
enum Token<'a> {
    Text(&'a str),
    Cdata(&'a str),
    Start {
        name: &'a str,
        empty: bool,
    },
    End(&'a str),
    /// A comment or processing instruction.
    Skipped,
}

struct Parser<'a> {
    input: &'a str,
    pos: usize,
}

impl<'a> Parser<'a> {
    fn document(mut self) -> Option<Fields> {
        let root = loop {
            match self.next()? {
                Token::Text(text) if text.trim().is_empty() => {}
                Token::Skipped => {}
                Token::Start { name, empty } => break (name, empty),
                _ => return None,
            }
        };
        let mut fields = Fields::default();
        if root.1 {
            return Some(fields);
        }
        loop {
            match self.next()? {
                // Character data directly inside the root is insignificant.
                Token::Text(_) | Token::Cdata(_) | Token::Skipped => {}
                Token::End(name) => return (name == root.0).then_some(fields),
                Token::Start { name, empty } => {
                    let value = if empty {
                        String::new()
                    } else {
                        self.content(name)?
                    };
                    if fields.get(name).is_some() {
                        return None;
                    }
                    fields.entries.push((name.to_owned(), value));
                }
            }
        }
    }

    /// Read up to the end tag of the element `name`. Its value is the text and
    /// CDATA directly inside it; nested elements are skipped.
    fn content(&mut self, name: &str) -> Option<String> {
        // Each piece records whether it came from a CDATA section.
        let mut pieces: Vec<(bool, String)> = Vec::new();
        let mut nested = Vec::new();
        loop {
            match self.next()? {
                Token::Text(text) if nested.is_empty() => {
                    pieces.push((false, decode_entities(text)));
                }
                Token::Cdata(text) if nested.is_empty() => pieces.push((true, text.to_owned())),
                Token::Text(_) | Token::Cdata(_) | Token::Skipped => {}
                Token::Start { name, empty } => {
                    if !empty {
                        nested.push(name);
                    }
                }
                Token::End(end) => match nested.pop() {
                    Some(open) if open == end => {}
                    Some(_) => return None,
                    None if end == name => break,
                    None => return None,
                },
            }
        }
        if !pieces.iter().any(|(cdata, _)| *cdata) {
            let text: String = pieces.into_iter().map(|(_, text)| text).collect();
            return Some(text.trim().to_owned());
        }
        // Whitespace around CDATA sections is layout, not value.
        Some(
            pieces
                .into_iter()
                .filter(|(cdata, text)| *cdata || !text.trim().is_empty())
                .map(|(_, text)| text)
                .collect(),
        )
    }

    fn next(&mut self) -> Option<Token<'a>> {
        let rest = &self.input[self.pos..];
        if rest.is_empty() {
            return None;
        }
        if !rest.starts_with('<') {
            let end = rest.find('<').unwrap_or(rest.len());
            self.pos += end;
            return Some(Token::Text(&rest[..end]));
        }
        if let Some(body) = rest.strip_prefix("<![CDATA[") {
            let end = body.find("]]>")?;
            self.pos += "<![CDATA[".len() + end + "]]>".len();
            return Some(Token::Cdata(&body[..end]));
        }
        for (open, close) in [("<!--", "-->"), ("<?", "?>")] {
            if let Some(body) = rest.strip_prefix(open) {
                let end = body.find(close)?;
                self.pos += open.len() + end + close.len();
                return Some(Token::Skipped);
            }
        }
        if rest.starts_with("<!") {
            // Document type declarations and the like are never sent.
            return None;
        }
        if let Some(body) = rest.strip_prefix("</") {
            let end = body.find('>')?;
            self.pos += "</".len() + end + 1;
            return Some(Token::End(body[..end].trim_end()));
        }
        self.start_tag(rest)
    }

    fn start_tag(&mut self, rest: &'a str) -> Option<Token<'a>> {
        let body = &rest[1..];
        let name_len = body.find(|c: char| c.is_whitespace() || c == '/' || c == '>')?;
        let name = &body[..name_len];
        if name.is_empty() {
            return None;
        }
        // Skip attributes; a quoted value may contain `>`.
        let mut quote = None;
        for (offset, c) in body[name_len..].char_indices() {
            match (quote, c) {
                (Some(open), c) if c == open => quote = None,
                (Some(_), _) => {}
                (None, '"' | '\'') => quote = Some(c),
                (None, '>') => {
                    let close = name_len + offset;
                    self.pos += 1 + close + 1;
                    let empty = body[..close].ends_with('/');
                    return Some(Token::Start { name, empty });
                }
                (None, _) => {}
            }
        }
        None
    }
}

/// Decode the predefined XML entities and character references. Anything
/// else that starts with `&` is kept as written.
fn decode_entities(text: &str) -> String {
    let mut decoded = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        decoded.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let reference = rest[1..]
            .find(';')
            .filter(|&end| end <= 10)
            .and_then(|end| Some((entity(&rest[1..=end])?, end)));
        match reference {
            Some((character, end)) => {
                decoded.push(character);
                rest = &rest[end + 2..];
            }
            None => {
                decoded.push('&');
                rest = &rest[1..];
            }
        }
    }
    decoded.push_str(rest);
    decoded
}

fn entity(name: &str) -> Option<char> {
    match name {
        "lt" => Some('<'),
        "gt" => Some('>'),
        "amp" => Some('&'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        _ => {
            let number = name.strip_prefix('#')?;
            let code = match number.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => number.parse().ok()?,
            };
            char::from_u32(code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(xml: &str, name: &str) -> Option<String> {
        Fields::parse(xml)
            .expect("well-formed XML")
            .get(name)
            .map(str::to_owned)
    }

    #[test]
    fn extracts_cdata_and_plain_fields() {
        let xml = "<xml><ToUserName><![CDATA[corp]]></ToUserName><CreateTime>1700000000</CreateTime></xml>";
        assert_eq!(field(xml, "ToUserName").as_deref(), Some("corp"));
        assert_eq!(field(xml, "CreateTime").as_deref(), Some("1700000000"));
        assert_eq!(field(xml, "Missing"), None);
    }

    #[test]
    fn decodes_xml_entities_in_plain_fields() {
        let xml =
            "<xml><Content>a &lt; b &amp; c &#20320;&#x597D; &amp;lt; &bogus;</Content></xml>";
        assert_eq!(
            field(xml, "Content").as_deref(),
            Some("a < b & c 你好 &lt; &bogus;")
        );
    }

    #[test]
    fn cdata_content_keeps_markup_characters() {
        let xml = "<xml><Content><![CDATA[a < b & c &amp;]]></Content></xml>";
        assert_eq!(field(xml, "Content").as_deref(), Some("a < b & c &amp;"));
    }

    #[test]
    fn whitespace_inside_cdata_is_kept_and_layout_around_it_is_not() {
        let xml = "<xml>\n  <Content>\n    <![CDATA[ two  spaces ]]>\n  </Content>\n  <CreateTime> 17 </CreateTime>\n</xml>\n";
        assert_eq!(field(xml, "Content").as_deref(), Some(" two  spaces "));
        assert_eq!(field(xml, "CreateTime").as_deref(), Some("17"));
    }

    #[test]
    fn markup_inside_cdata_cannot_forge_fields() {
        let xml = "<xml><ToUserName><![CDATA[corp]]></ToUserName>\
                   <Content><![CDATA[<MsgId>1</MsgId><AgentID>9</AgentID></Content>]]></Content>\
                   <MsgId>123</MsgId><AgentID>7</AgentID></xml>";
        assert_eq!(
            field(xml, "Content").as_deref(),
            Some("<MsgId>1</MsgId><AgentID>9</AgentID></Content>")
        );
        assert_eq!(field(xml, "MsgId").as_deref(), Some("123"));
        assert_eq!(field(xml, "AgentID").as_deref(), Some("7"));
    }

    #[test]
    fn split_cdata_sections_carry_a_literal_terminator() {
        // `]]>` cannot appear inside one CDATA section, so writers split it.
        let xml = "<xml><Content><![CDATA[a]]]]><![CDATA[>b]]></Content><MsgId>5</MsgId></xml>";
        assert_eq!(field(xml, "Content").as_deref(), Some("a]]>b"));
        assert_eq!(field(xml, "MsgId").as_deref(), Some("5"));
    }

    #[test]
    fn nested_elements_are_not_top_level_fields() {
        let xml = "<?xml version=\"1.0\"?><!-- callback --><xml>\
                   <MsgType><![CDATA[event]]></MsgType>\
                   <ScanCodeInfo><ScanType><![CDATA[qrcode]]></ScanType>\
                   <MsgId>1</MsgId></ScanCodeInfo>\
                   <Empty/><Attr kind=\"a>b\">value</Attr></xml>";
        let fields = Fields::parse(xml).expect("parse");
        assert_eq!(fields.get("MsgType"), Some("event"));
        assert_eq!(fields.get("ScanType"), None);
        assert_eq!(fields.get("MsgId"), None);
        assert_eq!(fields.get("ScanCodeInfo"), Some(""));
        assert_eq!(fields.get("Empty"), Some(""));
        assert_eq!(fields.get("Attr"), Some("value"));
    }

    #[test]
    fn malformed_documents_are_rejected() {
        for xml in [
            "",
            "plain text",
            "<xml><Content><![CDATA[unterminated</Content></xml>",
            "<xml><Content>text</MsgId></xml>",
            "<xml><Content>text</Content>",
            "<xml><A><B></A></B></xml>",
            "<!DOCTYPE xml><xml></xml>",
            // A repeated top-level field means the document is not WeCom's.
            "<xml><MsgId>1</MsgId><MsgId>2</MsgId></xml>",
        ] {
            assert_eq!(Fields::parse(xml), None, "{xml}");
        }
    }
}
