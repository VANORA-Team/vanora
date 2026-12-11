//! ACP prompt blocks translated to native Vanora prompt input.

use crate::runtime::{RawImageContent, parse_image_contents};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

pub(in crate::cli::acp) struct Prompt {
    pub(in crate::cli::acp) text: String,
    pub(in crate::cli::acp) images: Vec<RawImageContent>,
}

pub(in crate::cli::acp) fn parse_prompt(blocks: Vec<Value>) -> Result<Prompt> {
    const MAX_TEXT_BYTES: usize = 2 * 1024 * 1024;

    let mut text = String::new();
    let mut images = Vec::new();
    for block in blocks {
        match block["type"].as_str() {
            Some("text") => text.push_str(block["text"].as_str().context("missing text")?),
            Some("image") => images.push(block),
            Some("resource_link") => {
                let uri = block["uri"].as_str().context("missing resource URI")?;
                let label = block["title"]
                    .as_str()
                    .or_else(|| block["name"].as_str())
                    .context("missing resource name")?;
                if !text.is_empty() {
                    text.push('\n');
                }
                // Dereferencing the resource still goes through the normal tools.
                text.push_str(&format!("Referenced resource: {label} ({uri})\n"));
            }
            Some("resource") => {
                let resource = &block["resource"];
                let uri = resource["uri"].as_str().context("missing resource URI")?;
                if let Some(value) = resource["text"].as_str() {
                    text.push_str(&format!("\nEmbedded resource ({uri}):\n{value}\n"));
                } else if let (Some(data), Some(mime)) = (
                    resource["blob"].as_str(),
                    resource["mimeType"]
                        .as_str()
                        .filter(|mime| mime.starts_with("image/")),
                ) {
                    images.push(json!({"type":"image", "data":data, "mimeType":mime}));
                } else {
                    bail!("unsupported embedded resource content");
                }
            }
            Some(kind) => bail!("unsupported ACP prompt content type {kind:?}"),
            None => bail!("ACP prompt content must include a type"),
        }
        ensure!(
            text.len() <= MAX_TEXT_BYTES,
            "ACP prompt text exceeds 2 MiB"
        );
    }
    ensure!(
        !text.trim().is_empty() || !images.is_empty(),
        "ACP prompt must include content"
    );
    Ok(Prompt {
        text,
        images: parse_image_contents(&images)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_text_resource_links_and_embedded_context() {
        let prompt = parse_prompt(vec![
            json!({"type": "text", "text": "Explain this"}),
            json!({"type": "resource_link", "name": "source.rs", "uri": "file:///tmp/source.rs"}),
            json!({"type": "resource", "resource": {"uri": "file:///tmp/excerpt", "text": "unsaved contents"}}),
        ])
        .unwrap();
        assert!(prompt.text.contains("source.rs"), "{}", prompt.text);
        assert!(
            prompt.text.contains("file:///tmp/source.rs"),
            "{}",
            prompt.text
        );
        let explain = prompt.text.find("Explain this").expect("prompt text");
        let embedded = prompt
            .text
            .find("unsaved contents")
            .expect("embedded resource text");
        assert!(explain < embedded);
    }

    #[test]
    fn rejects_unsupported_and_malformed_content_instead_of_silently_discarding_it() {
        for block in [
            json!({"type": "audio", "mimeType": "audio/wav", "data": "AAAA"}),
            json!({"type": "resource_link", "name": "missing-uri"}),
            json!({"type": "image", "mimeType": "image/png", "data": "invalid"}),
        ] {
            assert!(parse_prompt(vec![json!({"type":"text","text":"valid"}), block]).is_err());
        }
    }
}
