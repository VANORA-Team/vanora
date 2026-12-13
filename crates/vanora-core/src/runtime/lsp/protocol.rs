//! Minimal LSP wire types and JSON-RPC framing.
//!
//! Only the messages the client sends and the subset of server results the
//! tools render are represented. Unknown fields are ignored so newer servers
//! keep working.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

pub(crate) async fn write_message<W>(writer: &mut W, value: &Value) -> Result<()>
where
    W: AsyncWrite + Unpin + ?Sized,
{
    let body = serde_json::to_vec(value).context("serialize LSP message")?;
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    writer
        .write_all(header.as_bytes())
        .await
        .context("write LSP header")?;
    writer.write_all(&body).await.context("write LSP body")?;
    writer.flush().await.context("flush LSP message")?;
    Ok(())
}

pub(crate) async fn read_message<R>(reader: &mut R) -> Result<Option<Value>>
where
    R: AsyncBufRead + Unpin + ?Sized,
{
    let mut content_length = None;
    let mut header_bytes = 0usize;
    loop {
        let mut line_bytes = Vec::new();
        loop {
            let available = reader.fill_buf().await.context("read LSP header")?;
            if available.is_empty() {
                if header_bytes == 0 && line_bytes.is_empty() {
                    return Ok(None);
                }
                bail!("LSP connection closed in the middle of a header");
            }
            let newline = available.iter().position(|byte| *byte == b'\n');
            let chunk_len = newline.map_or(available.len(), |index| index + 1);
            if header_bytes.saturating_add(chunk_len) > MAX_HEADER_BYTES {
                bail!("LSP header exceeds {MAX_HEADER_BYTES} bytes");
            }
            line_bytes.extend_from_slice(&available[..chunk_len]);
            reader.consume(chunk_len);
            header_bytes += chunk_len;
            if newline.is_some() {
                break;
            }
        }
        let line = String::from_utf8(line_bytes).context("read LSP header")?;
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = Some(
                value
                    .trim()
                    .parse::<usize>()
                    .with_context(|| format!("invalid LSP Content-Length {value:?}"))?,
            );
        }
    }
    let length = content_length.context("LSP message has no Content-Length header")?;
    if length > MAX_MESSAGE_BYTES {
        bail!("LSP message exceeds {MAX_MESSAGE_BYTES} bytes");
    }
    let mut body = vec![0u8; length];
    reader
        .read_exact(&mut body)
        .await
        .context("read LSP body")?;
    let value = serde_json::from_slice(&body).context("parse LSP message")?;
    Ok(Some(value))
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct Position {
    pub line: u32,
    pub character: u32,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct Range {
    pub start: Position,
    pub end: Position,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Diagnostic {
    pub range: Range,
    #[serde(default)]
    pub severity: Option<u32>,
    #[serde(default)]
    pub source: Option<String>,
    pub message: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ServerCapabilities {
    #[serde(default)]
    pub position_encoding: Option<String>,
    #[serde(default)]
    pub diagnostic_provider: Option<Value>,
}

impl ServerCapabilities {
    pub(crate) fn pulls_diagnostics(&self) -> bool {
        match &self.diagnostic_provider {
            Some(Value::Bool(value)) => *value,
            Some(Value::Null) | None => false,
            Some(_) => true,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PublishDiagnosticsParams {
    pub uri: String,
    #[serde(default)]
    pub version: Option<i64>,
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
}

pub(crate) fn response_error(id: Value, code: i64, message: &str) -> Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": message},
    })
}

pub(crate) fn response_result(id: Value, result: Value) -> Value {
    serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result})
}

pub(crate) fn error_message(error: &Value) -> String {
    let code = error.get("code").and_then(Value::as_i64);
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("unknown error");
    match code {
        Some(code) => format!("{message} (code {code})"),
        None => message.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    #[tokio::test]
    async fn framing_round_trip() {
        let value = serde_json::json!({"jsonrpc": "2.0", "method": "测试", "params": {"x": 1}});
        let body = serde_json::to_vec(&value).unwrap();
        let mut bytes = Vec::new();
        write_message(&mut bytes, &value).await.unwrap();
        // An LSP peer parses exact header bytes; the non-ASCII method makes a
        // byte-count/chars-count mix-up visible in the Content-Length line.
        let mut expected = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
        expected.extend_from_slice(&body);
        assert_eq!(bytes, expected);

        // Read a frame produced by a peer with an extra header, rather than
        // feeding write_message's output back into read_message.
        let peer = format!(
            "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            String::from_utf8(body).unwrap()
        );
        let mut reader = BufReader::new(peer.as_bytes());
        assert_eq!(read_message(&mut reader).await.unwrap(), Some(value));
        assert_eq!(read_message(&mut reader).await.unwrap(), None);
    }

    #[tokio::test]
    async fn extra_headers_and_case_are_accepted() {
        let body = br#"{"jsonrpc":"2.0","id":1,"result":null}"#;
        let message = format!(
            "content-type: application/vscode-jsonrpc; charset=utf-8\r\nContent-length: {}\r\n\r\n{}",
            body.len(),
            std::str::from_utf8(body).unwrap()
        );
        let mut reader = BufReader::new(message.as_bytes());
        let value = read_message(&mut reader).await.unwrap().unwrap();
        assert_eq!(value["id"], 1);
    }

    #[tokio::test]
    async fn missing_length_is_an_error() {
        let mut reader = BufReader::new(b"Content-Type: application/json\r\n\r\n{}".as_slice());
        let error = read_message(&mut reader).await.unwrap_err();
        assert!(error.to_string().contains("Content-Length"));
    }

    #[tokio::test]
    async fn oversized_length_is_rejected_before_allocating() {
        let message = format!("Content-Length: {}\r\n\r\n", MAX_MESSAGE_BYTES + 1);
        let mut reader = BufReader::new(message.as_bytes());
        let error = read_message(&mut reader).await.unwrap_err();
        assert!(error.to_string().contains("exceeds"));
    }

    #[tokio::test]
    async fn truncated_body_is_an_error() {
        let mut reader = BufReader::new(b"Content-Length: 10\r\n\r\n{}".as_slice());
        assert!(read_message(&mut reader).await.is_err());
    }

    #[tokio::test]
    async fn oversized_header_line_without_newline_is_rejected() {
        let bytes = vec![b'X'; MAX_HEADER_BYTES + 128];
        let mut reader = BufReader::new(bytes.as_slice());
        let error = read_message(&mut reader).await.unwrap_err();
        assert!(error.to_string().contains("exceeds"), "{error:#}");
    }

    #[test]
    fn pull_diagnostics_capability_accepts_options() {
        let capabilities: ServerCapabilities = serde_json::from_value(
            serde_json::json!({"diagnosticProvider": {"interFileDependencies": true}}),
        )
        .unwrap();
        assert!(capabilities.pulls_diagnostics());
        let disabled: ServerCapabilities =
            serde_json::from_value(serde_json::json!({"diagnosticProvider": false})).unwrap();
        assert!(!disabled.pulls_diagnostics());
    }
}
