//! Publish the active session branch as an unlisted Vanora link.

use std::{borrow::Cow, sync::LazyLock, time::Duration};

use anyhow::{Context, Result, ensure};
use regex::Regex;
use reqwest::{StatusCode, Url, header};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{SessionSnapshot, model::user_entry_content, resolve_pi_credential_token};

const ARTIFACTS_URL: &str = "https://vanora.dev/v1/artifacts";
const MAX_SESSION_BYTES: usize = 4 * 1024 * 1024;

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
        .filter(|key| !key.trim().is_empty())
    {
        Some(key) => Ok(Some(key)),
        None => resolve_pi_credential_token("vanora").await,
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
    let status = response.status();
    ensure!(
        status != StatusCode::UNAUTHORIZED,
        "Vanora sign-in or API key was rejected"
    );
    ensure!(
        status == StatusCode::CREATED,
        "Vanora rejected the share (HTTP {status})"
    );

    #[derive(Deserialize)]
    struct Created {
        artifact: Artifact,
    }
    #[derive(Deserialize)]
    struct Artifact {
        id: String,
        canonical_url: String,
    }

    let Created { artifact } = response
        .json()
        .await
        .map_err(reqwest::Error::without_url)
        .context("Invalid Vanora share response")?;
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

pub(crate) fn share_jsonl(snapshot: &SessionSnapshot, key: &str) -> Result<Vec<u8>> {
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
    ensure!(
        body.len() > header_size,
        "There are no conversation messages to share"
    );
    Ok(body)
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
    static SECRETS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
        r#"(?i)(https?://)[^\s/@]+:[^\s/@]+@|"#,
        r#"((?:bearer\s+|[\w.-]*(?:api[_-]?key|token|secret|password|credential)[\w.-]*["']?\s*[:=]\s*))(?:\"[^"\r\n]+\"|'[^'\r\n]+'|[^\s,}\]&#]+)|"#,
        r#"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----|"#,
        r#"\b(?:sk-[\w-]{8,}|gh[pousr]_\w{12,}|github_pat_\w{12,}|eyJ[\w-]+\.[\w-]+\.[\w-]+)\b"#
    )).expect("valid share redaction pattern")
    });
    let text = if key.is_empty() {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(text.replace(key, "[redacted]"))
    };
    SECRETS
        .replace_all(&text, |parts: &regex::Captures<'_>| {
            if let Some(scheme) = parts.get(1) {
                format!("{}[redacted]@", scheme.as_str())
            } else {
                format!(
                    "{}[redacted]",
                    parts.get(2).map_or("", |part| part.as_str())
                )
            }
        })
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SessionMetadata, SessionStore};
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
}
