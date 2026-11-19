//! Flat XML field extraction for WeCom callback bodies.
//!
//! WeCom callback XML is a single `<xml>` element whose children are text or
//! CDATA values, so a full XML parser is unnecessary.

/// Return the text of the first `<name>` child element.
pub fn field(xml: &str, name: &str) -> Option<String> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    let raw = xml[start..end].trim();
    if let Some(inner) = raw
        .strip_prefix("<![CDATA[")
        .and_then(|inner| inner.strip_suffix("]]>"))
    {
        return Some(inner.to_owned());
    }
    Some(decode_entities(raw))
}

fn decode_entities(value: &str) -> String {
    value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_cdata_and_plain_fields() {
        let xml = "<xml><ToUserName><![CDATA[corp]]></ToUserName><CreateTime>1700000000</CreateTime></xml>";
        assert_eq!(field(xml, "ToUserName").as_deref(), Some("corp"));
        assert_eq!(field(xml, "CreateTime").as_deref(), Some("1700000000"));
        assert_eq!(field(xml, "Missing"), None);
    }

    #[test]
    fn decodes_xml_entities_in_plain_fields() {
        let xml = "<xml><Content>a &lt; b &amp; c</Content></xml>";
        assert_eq!(field(xml, "Content").as_deref(), Some("a < b & c"));
    }

    #[test]
    fn cdata_content_keeps_markup_characters() {
        let xml = "<xml><Content><![CDATA[a < b & c]]></Content></xml>";
        assert_eq!(field(xml, "Content").as_deref(), Some("a < b & c"));
    }
}
