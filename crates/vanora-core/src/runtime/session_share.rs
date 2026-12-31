//! Publish the active session branch as an unlisted Vanora link.

use std::{borrow::Cow, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use reqwest::{StatusCode, Url, header};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::runtime::{SessionSnapshot, model::user_entry_content, resolve_pi_credential_token};

const ARTIFACTS_URL: &str = "https://vanora.dev/v1/artifacts";
const MAX_SESSION_BYTES: usize = 4 * 1024 * 1024;
const MAX_RECEIPT_BYTES: usize = 64 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 4 * 1024;
const MAX_ERROR_DETAIL_CHARS: usize = 240;

/// Publish a snapshot after the client has confirmed sharing with the user.
pub async fn share_session(snapshot: &SessionSnapshot) -> Result<String> {
    let key = support_credential()
        .await?
        .context("Sign in to Vanora with /login or set VANORA_API_KEY")?;
    upload(snapshot, &key, ARTIFACTS_URL).await
}

pub(crate) async fn support_credential() -> Result<Option<String>> {
    match std::env::var("VANORA_API_KEY")
        .ok()
        .map(|key| key.trim().to_owned())
        .filter(|key| !key.is_empty())
    {
        Some(key) => Ok(Some(key)),
        None => resolve_pi_credential_token("vanora").await,
    }
}

/// Resolve a local Vanora credential for optional attribution without letting
/// a stale or unrefreshable OAuth login block anonymous bug reports.
pub(crate) async fn optional_support_credential() -> Option<String> {
    if let Some(key) = std::env::var("VANORA_API_KEY")
        .ok()
        .map(|key| key.trim().to_owned())
        .filter(|key| !key.is_empty())
    {
        return Some(key);
    }
    match resolve_pi_credential_token("vanora").await {
        Ok(token) => token,
        Err(error) => {
            log::warn!(
                "vanora: could not resolve stored Vanora credential for bug report; submitting anonymously: {error:#}"
            );
            None
        }
    }
}

async fn upload(snapshot: &SessionSnapshot, key: &str, endpoint: &str) -> Result<String> {
    let title = redact(snapshot.display_name().unwrap_or("Vanora session"), key)
        .chars()
        .take(120)
        .collect::<String>();
    let body = share_jsonl(snapshot, key)?;
    let response = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(45))
        .build()?
        .post(endpoint)
        .query(&[("visibility", "unlisted"), ("title", &title)])
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .bearer_auth(key)
        .body(body)
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context("Upload session to vanora.dev")?;
    let body = read_vanora_receipt_bytes(response, "share", true, key).await?;

    #[derive(Deserialize)]
    struct Created {
        artifact: Artifact,
    }
    #[derive(Deserialize)]
    struct Artifact {
        id: String,
        canonical_url: String,
    }

    let Created { artifact } =
        serde_json::from_slice(&body).context("Invalid Vanora share response")?;
    let link = Url::parse(&artifact.canonical_url).context("Invalid Vanora share link")?;
    ensure!(
        !artifact.id.is_empty()
            && artifact
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            && link.scheme() == "https"
            && link.host().is_some()
            && link.username().is_empty()
            && link.password().is_none()
            && link.query().is_none()
            && link.fragment().is_none()
            && matches!(
                link.path().rsplit_once('/'),
                Some(("/share" | "/v1/artifacts", id)) if id == artifact.id
            ),
        "Invalid Vanora share link"
    );
    Ok(link.into())
}

pub(crate) async fn read_vanora_receipt_bytes(
    mut response: reqwest::Response,
    action: &str,
    authenticated: bool,
    key: &str,
) -> Result<Vec<u8>> {
    let status = response.status();
    if !matches!(status, StatusCode::OK | StatusCode::CREATED) {
        let mut error_body = Vec::new();
        while error_body.len() < MAX_ERROR_BODY_BYTES {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    let remaining = MAX_ERROR_BODY_BYTES - error_body.len();
                    error_body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                }
                Ok(None) | Err(_) => break,
            }
        }
        let detail = extract_vanora_error_detail(&error_body, key);
        let base = if status == StatusCode::UNAUTHORIZED
            || (authenticated && status == StatusCode::FORBIDDEN)
        {
            "Vanora sign-in or API key was rejected".to_owned()
        } else if status.is_redirection() {
            format!("Vanora {action} endpoint redirected the request (HTTP {status})")
        } else {
            format!("Vanora rejected the {action} (HTTP {status})")
        };
        match detail {
            Some(detail) => bail!("{base}: {detail}"),
            None => bail!("{base}"),
        }
    }

    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)
        .with_context(|| format!("Invalid Vanora {action} response"))?
    {
        ensure!(
            chunk.len() <= MAX_RECEIPT_BYTES - body.len(),
            "Invalid Vanora {action} response"
        );
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn extract_vanora_error_detail(body: &[u8], key: &str) -> Option<String> {
    let raw = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| {
            value["error"]["message"]
                .as_str()
                .or_else(|| value["error"].as_str())
                .or_else(|| value["message"].as_str())
                .or_else(|| value["detail"].as_str())
                .map(str::to_owned)
        })
        .or_else(|| {
            let text = std::str::from_utf8(body).ok()?.trim();
            (!text.is_empty() && !text.starts_with('<')).then(|| text.to_owned())
        })?;
    let collapsed = redact(&raw, key)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let bounded: String = collapsed.chars().take(MAX_ERROR_DETAIL_CHARS).collect();
    (!bounded.is_empty()).then_some(bounded)
}

pub(crate) fn share_jsonl(snapshot: &SessionSnapshot, key: &str) -> Result<Vec<u8>> {
    optional_share_jsonl(snapshot, key)?.context("There are no conversation messages to share")
}

pub(crate) fn optional_share_jsonl(
    snapshot: &SessionSnapshot,
    key: &str,
) -> Result<Option<Vec<u8>>> {
    // The Pi-shaped text records work with both deployed versions of the viewer.
    let mut body = serde_json::to_vec(&json!({"type":"session", "id":snapshot.id}))?;
    body.push(b'\n');
    let header_size = body.len();
    for entry in snapshot
        .active_branch()?
        .into_iter()
        .filter(|entry| entry.kind == "message")
    {
        let data = &entry.data;
        let (role, text) = if let Some(user) = user_entry_content(data) {
            ("user", Cow::Borrowed(user.text.unwrap_or_default()))
        } else {
            let payload = &data["payload"];
            match data["type"].as_str() {
                Some("assistant") => ("assistant", message_text(payload, "text")),
                Some("tool_result") => ("toolResult", message_text(payload, "content")),
                _ => continue,
            }
        };
        if text.is_empty() {
            continue;
        }
        serde_json::to_writer(
            &mut body,
            &json!({
                "type":"message", "message":{"role":role, "content":redact(&text, key)}
            }),
        )?;
        body.push(b'\n');
        ensure!(
            body.len() <= MAX_SESSION_BYTES,
            "Session share exceeds 4 MiB"
        );
    }
    Ok((body.len() > header_size).then_some(body))
}

fn message_text<'a>(payload: &'a Value, field: &str) -> Cow<'a, str> {
    if let Some(text) = payload[field].as_str().filter(|text| !text.is_empty()) {
        return Cow::Borrowed(text);
    }
    Cow::Owned(
        payload["replay"]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|block| block["type"] == "text")
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

pub(crate) fn redact(text: &str, key: &str) -> String {
    crate::runtime::privacy::redact_text_with_key(text, key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{SessionMetadata, SessionStore};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[tokio::test]
    async fn uploads_the_current_branch_as_unlisted_text() -> Result<()> {
        assert_share_upload("https://vanora.dev/share/sample").await?;
        assert_share_upload("https://vanora.dev/v1/artifacts/sample").await
    }

    async fn assert_share_upload(canonical_url: &'static str) -> Result<()> {
        let workspace = tempfile::tempdir()?;
        let store = SessionStore::project(workspace.path());
        let session = store.create(SessionMetadata::new(json!({
            "name": "Share fixture", "cwd": "/private/workspace",
        })))?;
        store.append(
            session.id,
            "message",
            json!({"type":"user", "payload":"abandoned branch"}),
        )?;
        store.reset_leaf(session.id)?;
        store.append(
            session.id,
            "message",
            json!({"type":"developer", "payload":"hidden prompt"}),
        )?;
        store.append(session.id, "message", json!({
            "type":"user_with_images", "payload":{"text":"Current question","images":[{"data":"private image"}]},
        }))?;
        store.append(session.id, "message", json!({
            "type":"tool_result", "payload":{"replay":{"content":[{"type":"text","text":"Tool output password=top-secret-value"}]}},
        }))?;
        let snapshot = store.load(session.id)?;

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}/v1/artifacts", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let mut buffer = [0; 4096];
            let (header_len, body_len) = loop {
                let n = stream.read(&mut buffer).await.unwrap();
                assert!(n > 0);
                raw.extend_from_slice(&buffer[..n]);
                if let Some(end) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
                    assert!(headers.starts_with(
                        "post /v1/artifacts?visibility=unlisted&title=share+fixture "
                    ));
                    assert!(headers.contains("authorization: bearer fixture-account-key"));
                    assert!(headers.contains("content-type: application/x-ndjson"));
                    let length = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .unwrap()
                        .parse::<usize>()
                        .unwrap();
                    break (end + 4, length);
                }
            };
            while raw.len() < header_len + body_len {
                let n = stream.read(&mut buffer).await.unwrap();
                assert!(n > 0);
                raw.extend_from_slice(&buffer[..n]);
            }
            let body = std::str::from_utf8(&raw[header_len..header_len + body_len]).unwrap();
            let entries = body
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .collect::<Vec<_>>();
            assert_eq!(entries.len(), 3);
            assert_eq!(entries[0]["type"], "session");
            assert_eq!(entries[1]["message"]["content"], "Current question");
            assert_eq!(entries[2]["message"]["role"], "toolResult");
            assert_eq!(
                entries[2]["message"]["content"],
                "Tool output password=[redacted]"
            );
            let response = json!({"artifact": {"id": "sample", "canonical_url": canonical_url}});
            let response = response.to_string();
            let response = format!(
                "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                response.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        let link = upload(&snapshot, "fixture-account-key", &endpoint).await?;
        assert_eq!(link, canonical_url);
        server.await?;
        Ok(())
    }

    #[tokio::test]
    async fn handles_remote_share_responses_and_error_details() -> Result<()> {
        let workspace = tempfile::tempdir()?;
        let store = SessionStore::project(workspace.path());
        let session = store.create(SessionMetadata::empty())?;
        store.append(
            session.id,
            "message",
            json!({"type": "user", "payload": "Hello"}),
        )?;
        let snapshot = store.load(session.id)?;

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}/v1/artifacts", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let responses = [
                (
                    "200 OK",
                    "application/json",
                    r#"{"artifact":{"id":"sample","canonical_url":"https://vanora.dev/share/sample"}}"#,
                ),
                ("200 OK", "text/html", "<!doctype html><html>not api</html>"),
                (
                    "503 Service Unavailable",
                    "application/json",
                    r#"{"error":"storage offline"}"#,
                ),
            ];
            for (status, content_type, body) in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut raw = Vec::new();
                let mut buffer = [0; 4096];
                let (header_len, body_len) = loop {
                    let n = stream.read(&mut buffer).await.unwrap();
                    assert!(n > 0);
                    raw.extend_from_slice(&buffer[..n]);
                    if let Some(end) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
                        let length = headers
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length: "))
                            .unwrap()
                            .parse::<usize>()
                            .unwrap();
                        break (end + 4, length);
                    }
                };
                while raw.len() < header_len + body_len {
                    let n = stream.read(&mut buffer).await.unwrap();
                    assert!(n > 0);
                    raw.extend_from_slice(&buffer[..n]);
                }
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });

        assert_eq!(
            upload(&snapshot, "fixture-account-key", &endpoint).await?,
            "https://vanora.dev/share/sample"
        );
        let html_err = format!(
            "{:#}",
            upload(&snapshot, "fixture-account-key", &endpoint)
                .await
                .unwrap_err()
        );
        assert!(
            html_err.contains("Invalid Vanora share response"),
            "{html_err}"
        );

        let server_err = format!(
            "{:#}",
            upload(&snapshot, "fixture-account-key", &endpoint)
                .await
                .unwrap_err()
        );
        assert!(
            server_err.contains(
                "Vanora rejected the share (HTTP 503 Service Unavailable): storage offline"
            ),
            "{server_err}"
        );

        server.await?;
        Ok(())
    }
}
