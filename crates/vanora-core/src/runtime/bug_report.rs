//! Private bug reports for Vanora support.

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use reqwest::multipart;
use serde::Deserialize;
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

use crate::runtime::{
    SessionSnapshot,
    session_share::{
        optional_share_jsonl, optional_support_credential, read_vanora_receipt_bytes, redact,
    },
};

const ENDPOINT: &str = "https://vanora.dev/v1/bug-reports";
const MAX_JSON_BYTES: usize = 512 * 1024;
/// Maximum characters kept from provider error text in diagnostics.
const MAX_DIAGNOSTIC_TEXT_CHARS: usize = 2000;

/// Submit a private report after the caller has obtained the user's consent.
/// A locally configured Vanora credential attributes the report when available.
pub async fn submit_bug_report(
    snapshot: Option<&SessionSnapshot>,
    description: &str,
    include_session: bool,
) -> Result<String> {
    let credential = optional_support_credential().await;
    upload(
        ENDPOINT,
        credential.as_deref(),
        snapshot,
        description,
        include_session,
    )
    .await
}

async fn upload(
    endpoint: &str,
    credential: Option<&str>,
    snapshot: Option<&SessionSnapshot>,
    description: &str,
    include_session: bool,
) -> Result<String> {
    let key = credential.unwrap_or_default();
    let branch = snapshot
        .map(SessionSnapshot::active_branch)
        .transpose()?
        .unwrap_or_default();
    let mut model = None;
    let mut assistant_count = 0;
    let mut recent_errors = Vec::new();
    let mut diagnostics_bytes = 0;
    for entry in branch
        .iter()
        .rev()
        .filter(|entry| entry.kind == "message" && entry.data["type"] == "assistant")
    {
        assistant_count += 1;
        let payload = &entry.data["payload"];
        let replay = &payload["replay"];
        let response_field = |field: &str| replay[field].as_str().map(|text| redact(text, key));
        if model.is_none() && replay["model"].is_string() {
            model = Some(json!({
                "id": response_field("model"),
                "name": response_field("model"),
                "provider": response_field("provider"),
                "api": response_field("api"),
            }));
        }
        let reason = replay["stopReason"]
            .as_str()
            .or_else(|| payload["stop_reason"].as_str());
        let diagnostics = replay["diagnostics"].as_array();
        if reason != Some("error") && diagnostics.is_none_or(Vec::is_empty) {
            continue;
        }
        // Provider error messages and diagnostic details can contain credentials or request data.
        let diagnostics = diagnostics
            .into_iter()
            .flatten()
            .map(|record| {
                json!({
                    "type": record["type"].as_str().map(|text| redact(text, key)),
                    "timestamp": record["timestamp"].as_u64(),
                    "status": record["details"]["status"].as_u64(),
                })
            })
            .collect::<Vec<_>>();
        let error_message = replay["errorMessage"]
            .as_str()
            .filter(|text| !text.is_empty())
            .or_else(|| {
                payload["error_message"]
                    .as_str()
                    .filter(|text| !text.is_empty())
            })
            .or_else(|| {
                payload["errorMessage"]
                    .as_str()
                    .filter(|text| !text.is_empty())
            })
            .map(|text| bounded_redacted_text(text, key));
        let raw_stop_reason = replay["rawStopReason"]
            .as_str()
            .filter(|text| !text.is_empty())
            .map(|text| bounded_redacted_text(text, key));
        let mut failure = json!({
            "entryId": entry.id,
            "timestamp": entry.created_at_ms,
            "provider": response_field("provider"),
            "model": response_field("model"),
            "stopReason": reason.map(|text| redact(text, key)),
            "diagnostics": diagnostics,
        });
        if let Some(error_message) = error_message {
            failure["errorMessage"] = json!(error_message);
        }
        if let Some(raw_stop_reason) = raw_stop_reason {
            failure["rawStopReason"] = json!(raw_stop_reason);
        }
        let size = serde_json::to_vec(&failure)?.len() + 1;
        if diagnostics_bytes + size <= MAX_JSON_BYTES - 1024 {
            diagnostics_bytes += size;
            recent_errors.push(failure);
        }
    }
    recent_errors.reverse();
    let session_id = snapshot.map(|snapshot| snapshot.id);
    let message_count = branch
        .iter()
        .filter(|entry| entry.kind == "message")
        .count();
    let attached_session = if include_session {
        let snapshot = snapshot.context("No session conversation is available to attach")?;
        optional_share_jsonl(snapshot, key)?
    } else {
        None
    };
    let mut report = json!({
        "schemaVersion": 1,
        "id": Uuid::new_v4(),
        "createdAt": OffsetDateTime::now_utc().format(&Rfc3339)?,
        "hint": redact(description, key),
        "environment": {
            "version": env!("CARGO_PKG_VERSION"),
            "platform": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
        },
        "session": {
            "id": session_id, "included": attached_session.is_some(), "summaryIncluded": false,
            "messageCount": message_count,
        },
    });
    if let Some(model) = model {
        report["model"] = model;
    }
    let diagnostics = json!({
        "schemaVersion": 1,
        "sessionId": session_id,
        "entryCount": branch.len(),
        "assistantMessageCount": assistant_count,
        "assistant": recent_errors,
        "crashes": [],
    });
    let mut data = multipart::Form::new()
        .part("report.json", json_part("report.json", &report)?)
        .part(
            "diagnostics.json",
            json_part("diagnostics.json", &diagnostics)?,
        );
    if let Some(jsonl) = attached_session {
        data = data.part(
            "session.jsonl",
            multipart::Part::bytes(jsonl)
                .file_name("session.jsonl")
                .mime_str("application/x-ndjson")?,
        );
    }
    let request = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(45))
        .build()?
        .post(endpoint)
        .multipart(data);
    let request = match credential {
        Some(credential) => request.bearer_auth(credential),
        None => request,
    };
    let response = request
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context("Submit bug report to vanora.dev")?;
    let body = read_vanora_receipt_bytes(response, "bug report", credential.is_some(), key).await?;

    #[derive(Deserialize)]
    struct Receipt {
        bug_report: ReportId,
    }
    #[derive(Deserialize)]
    struct ReportId {
        id: String,
    }
    let receipt: Receipt =
        serde_json::from_slice(&body).context("Invalid Vanora bug report response")?;
    let id = receipt.bug_report.id;
    ensure!(
        !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "Invalid Vanora bug report ID"
    );
    Ok(id)
}

fn bounded_redacted_text(text: &str, key: &str) -> String {
    redact(text, key)
        .chars()
        .take(MAX_DIAGNOSTIC_TEXT_CHARS)
        .collect()
}

fn json_part(name: &str, value: &Value) -> Result<multipart::Part> {
    let bytes = serde_json::to_vec(value)?;
    ensure!(bytes.len() <= MAX_JSON_BYTES, "{name} exceeds 512 KiB");
    Ok(multipart::Part::bytes(bytes)
        .file_name(name.to_owned())
        .mime_str("application/json")?)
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
    async fn posts_private_diagnostics_anonymously_and_attaches_text_only_by_choice() -> Result<()>
    {
        const CREDENTIAL: &str = "sk-supportcredential1234567890";
        let workspace = tempfile::tempdir()?;
        let store = SessionStore::project(workspace.path());
        let session = store.create(SessionMetadata::empty())?;
        store.append(
            session.id,
            "message",
            json!({"type": "user", "payload": "private conversation text"}),
        )?;
        store.append(session.id, "message", json!({
            "type": "assistant",
            "payload": {
                "text": "private model answer",
                "replay": {"provider":"fixture", "model":"model", "api":"fixture", "stopReason":"error",
                    "errorMessage":"provider request failed: password=fixture-password api_key=fixture-api-key https://fixture-user:fixture-url-secret@api.example.test/v1 sk-fixturetoken1234567890 vgr_0123456789abcdef0123456789abcdef",
                    "rawStopReason":"content_filter",
                    "diagnostics":[{"type":"failure","details":{"status":502,"body":"private response body"}}]},
            },
        }))?;
        let long_fallback = format!(
            "fallback request password=fallback-secret {} tail-sentinel",
            "x".repeat(3000)
        );
        store.append(session.id, "message", json!({
            "type": "assistant",
            "payload": {
                "text": "",
                "stop_reason": "error",
                "error_message": long_fallback,
                "replay": {"provider":"fixture", "model":"model", "api":"fixture", "stopReason":"error"},
            },
        }))?;
        store.append(session.id, "message", json!({
            "type": "assistant",
            "payload": {
                "text": "",
                "stop_reason": "error",
                "errorMessage": "camel fallback password=camel-secret",
                "replay": {"provider":"fixture", "model":"model", "api":"fixture", "stopReason":"error"},
            },
        }))?;
        let snapshot = store.load(session.id)?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}/v1/bug-reports", listener.local_addr()?);
        let server = tokio::spawn(async move {
            for include_session in [false, true] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut raw = Vec::new();
                let mut buffer = [0; 4096];
                let (header_len, body_len) = loop {
                    let n = stream.read(&mut buffer).await.unwrap();
                    assert!(n > 0);
                    raw.extend_from_slice(&buffer[..n]);
                    if let Some(end) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
                        assert!(headers.starts_with("post /v1/bug-reports "));
                        assert!(headers.contains("content-type: multipart/form-data; boundary="));
                        assert_eq!(
                            headers.contains(&format!("authorization: bearer {CREDENTIAL}")),
                            include_session
                        );
                        assert_eq!(headers.contains("authorization:"), include_session);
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
                for name in ["report.json", "diagnostics.json"] {
                    assert!(body.contains(&format!("name=\"{name}\"; filename=\"{name}\"")));
                }
                assert!(body.contains("\"model\":\"model\""));
                assert!(body.contains("\"status\":502"));
                assert!(body.contains("\"stopReason\":\"error\""));
                assert!(body.contains("\"rawStopReason\":\"content_filter\""));
                assert!(body.contains(
                    "\"errorMessage\":\"provider request failed: password=[redacted] api_key=[redacted] https://[redacted]@api.example.test/v1 [redacted] [redacted]\""
                ));
                assert!(body.contains("\"errorMessage\":\"fallback request password=[redacted] "));
                assert!(body.contains("\"errorMessage\":\"camel fallback password=[redacted]\""));
                assert!(body.contains("Reproduction password=[redacted]"));
                assert!(!body.contains("description-secret"));
                assert!(!body.contains("\"vanoraEnvironmentVariables\""));
                assert!(!body.contains("fixture-password"));
                assert!(!body.contains("fixture-api-key"));
                assert!(!body.contains("fixture-user"));
                assert!(!body.contains("fixture-url-secret"));
                assert!(!body.contains("sk-fixturetoken"));
                assert!(!body.contains("vgr_0123456789abcdef0123456789abcdef"));
                assert!(!body.contains("fallback-secret"));
                assert!(!body.contains("camel-secret"));
                assert!(!body.contains("tail-sentinel"));
                assert!(!body.contains("private response body"));
                assert_eq!(
                    body.contains("name=\"session.jsonl\"; filename=\"session.jsonl\""),
                    include_session
                );
                assert_eq!(body.contains("private conversation text"), include_session);
                assert_eq!(body.contains("\"included\":true"), include_session);
                let response = r#"{"ok":true,"bug_report":{"id":"receipt"}}"#;
                let response = format!(
                    "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                    response.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let description = "Reproduction password=description-secret";
        assert_eq!(
            upload(&endpoint, None, Some(&snapshot), description, false).await?,
            "receipt"
        );
        assert_eq!(
            upload(
                &endpoint,
                Some(CREDENTIAL),
                Some(&snapshot),
                description,
                true
            )
            .await?,
            "receipt"
        );
        server.await?;
        Ok(())
    }

    #[tokio::test]
    async fn handles_remote_responses_and_empty_conversation_attachments() -> Result<()> {
        let workspace = tempfile::tempdir()?;
        let store = SessionStore::project(workspace.path());
        let empty = store.create(SessionMetadata::empty())?;
        let snapshot = store.load(empty.id)?;

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}/v1/bug-reports", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let responses = [
                (
                    "200 OK",
                    "application/json",
                    r#"{"ok":true,"bug_report":{"id":"ok-200"}}"#,
                    true,
                ),
                (
                    "200 OK",
                    "text/html",
                    "<!doctype html><html>spa fallback</html>",
                    false,
                ),
                (
                    "502 Bad Gateway",
                    "application/json",
                    r#"{"error":{"message":"upstream down password=secret-pass"}}"#,
                    false,
                ),
                (
                    "403 Forbidden",
                    "application/json",
                    r#"{"message":"key revoked"}"#,
                    false,
                ),
                ("308 Permanent Redirect", "text/plain", "", false),
            ];
            for (status, content_type, body, verify_empty_attachment) in responses {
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
                if verify_empty_attachment {
                    let request_body =
                        std::str::from_utf8(&raw[header_len..header_len + body_len]).unwrap();
                    assert!(request_body.contains("\"included\":false"));
                    assert!(!request_body.contains("name=\"session.jsonl\""));
                }
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });

        assert_eq!(
            upload(&endpoint, None, Some(&snapshot), "empty session bug", true).await?,
            "ok-200"
        );
        let html_err = format!(
            "{:#}",
            upload(&endpoint, None, Some(&snapshot), "html", false)
                .await
                .unwrap_err()
        );
        assert!(
            html_err.contains("Invalid Vanora bug report response"),
            "{html_err}"
        );

        let gateway_err = format!(
            "{:#}",
            upload(&endpoint, None, Some(&snapshot), "502", false)
                .await
                .unwrap_err()
        );
        assert!(
            gateway_err.contains(
                "Vanora rejected the bug report (HTTP 502 Bad Gateway): upstream down password=[redacted]"
            ),
            "{gateway_err}"
        );
        assert!(!gateway_err.contains("secret-pass"), "{gateway_err}");

        let auth_err = format!(
            "{:#}",
            upload(&endpoint, Some("sk-fixture"), Some(&snapshot), "403", false)
                .await
                .unwrap_err()
        );
        assert!(
            auth_err.contains("Vanora sign-in or API key was rejected: key revoked"),
            "{auth_err}"
        );

        let redirect_err = format!(
            "{:#}",
            upload(&endpoint, None, Some(&snapshot), "308", false)
                .await
                .unwrap_err()
        );
        assert!(
            redirect_err.contains(
                "Vanora bug report endpoint redirected the request (HTTP 308 Permanent Redirect)"
            ),
            "{redirect_err}"
        );

        server.await?;
        Ok(())
    }
}
