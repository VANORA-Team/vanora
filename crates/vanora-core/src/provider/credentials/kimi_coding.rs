//! Refresh Pi's Kimi Code subscription credential.

use std::{env, time::Duration};

use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde_json::Value;
use tokio::time::sleep;

use super::RefreshedToken;

const CLIENT_ID: &str = "17e5f671-d194-4dfb-9706-5516cb48c098";
const DEFAULT_OAUTH_HOST: &str = "https://auth.kimi.com";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const REFRESH_MAX_RETRIES: usize = 3;

pub(super) async fn request_refresh(refresh_token: &str) -> Result<RefreshedToken> {
    let host = oauth_host();
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(REQUEST_TIMEOUT)
        .build()
        .context("create HTTP client for Pi Kimi Code token refresh")?;
    let mut last_error = None;
    for attempt in 0..=REFRESH_MAX_RETRIES {
        if attempt > 0 {
            sleep(Duration::from_secs(1 << (attempt - 1))).await;
        }
        let response = client
            .post(format!("{host}/api/oauth/token"))
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .header(reqwest::header::ACCEPT, "application/json")
            .form(&[
                ("client_id", CLIENT_ID),
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
            ])
            .send()
            .await;
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                last_error = Some(error.to_string());
                continue;
            }
        };
        let status = response.status();
        // Pi's readJson() accepts JSON objects and arrays, but not scalars.
        let body = response
            .json::<Value>()
            .await
            .ok()
            .filter(|value| value.is_object() || value.is_array());
        if status.is_success() {
            return parse_token(body.as_ref());
        }
        let oauth_error = body
            .as_ref()
            .and_then(|value| value.get("error"))
            .and_then(Value::as_str);
        if status == reqwest::StatusCode::UNAUTHORIZED
            || status == reqwest::StatusCode::FORBIDDEN
            || oauth_error == Some("invalid_grant")
        {
            let description = body
                .as_ref()
                .and_then(|value| value.get("error_description"))
                .and_then(Value::as_str)
                .map(|value| format!(": {value}"))
                .unwrap_or_default();
            bail!("Kimi Code token refresh unauthorized (status {status}){description}");
        }
        if (status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error())
            && attempt < REFRESH_MAX_RETRIES
        {
            last_error = Some(format!(
                "Kimi Code token refresh failed with status {status}"
            ));
            continue;
        }
        let detail = safe_error_detail(body.as_ref(), refresh_token);
        if detail.is_empty() {
            bail!("Kimi Code token refresh failed with status {status}");
        }
        bail!("Kimi Code token refresh failed with status {status}: {detail}");
    }
    bail!(
        "{}",
        last_error.unwrap_or_else(|| "Kimi Code token refresh failed".to_owned())
    )
}

fn parse_token(payload: Option<&Value>) -> Result<RefreshedToken> {
    let payload = payload.filter(|value| value.is_object() || value.is_array());
    let access = payload
        .and_then(|payload| payload.get("access_token"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let refresh = payload
        .and_then(|payload| payload.get("refresh_token"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let expires_in = payload
        .and_then(|payload| payload.get("expires_in"))
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0);
    let (Some(access), Some(refresh), Some(expires_in)) = (access, refresh, expires_in) else {
        let mut missing = Vec::new();
        if access.is_none() {
            missing.push("access_token");
        }
        if refresh.is_none() {
            missing.push("refresh_token");
        }
        if expires_in.is_none() {
            missing.push("expires_in");
        }
        bail!(
            "Kimi Code token refresh response missing fields: {}",
            missing.join(", ")
        );
    };
    let expires = super::now_millis()?
        // Pi stores Date.now() + expires_in * 1000 without rounding. The
        // shared Rust credential format stores whole milliseconds, so truncate
        // the fractional millisecond as the closest representable equivalent.
        .saturating_add((expires_in * 1000.0) as u128)
        .try_into()
        .context("Kimi Code OAuth refresh expiry is out of range")?;
    Ok(RefreshedToken::new(
        access.to_owned(),
        refresh.to_owned(),
        expires,
    ))
}

fn safe_error_detail(payload: Option<&Value>, refresh_token: &str) -> String {
    let Some(object) = payload.and_then(Value::as_object) else {
        return String::new();
    };
    let mut parts = Vec::new();
    for field in ["error", "error_description", "detail", "message"] {
        if let Some(value) = object
            .get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let redacted = if refresh_token.is_empty() {
                value.to_owned()
            } else {
                value.replace(refresh_token, "[REDACTED]")
            };
            parts.push(redacted);
        }
    }
    let detail = parts.join(": ");
    if detail.chars().count() > 300 {
        format!("{}…", detail.chars().take(300).collect::<String>())
    } else {
        detail
    }
}

fn oauth_host() -> String {
    env::var("KIMI_CODE_OAUTH_HOST")
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            env::var("KIMI_OAUTH_HOST")
                .ok()
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| DEFAULT_OAUTH_HOST.to_owned())
        .trim_end_matches('/')
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_token_error_omits_secret_tokens() {
        let payload = json!({
            "access_token": "kimi-secret-access-token",
            "refresh_token": "kimi-secret-refresh-token"
        });
        let error = parse_token(Some(&payload))
            .err()
            .expect("missing expires_in must fail");
        let message = error.to_string();
        assert!(message.contains("expires_in"), "{message}");
        assert!(!message.contains("kimi-secret-access-token"), "{message}");
        assert!(!message.contains("kimi-secret-refresh-token"), "{message}");
    }

    #[test]
    fn safe_error_detail_omits_token_fields_and_redacts_refresh_token() {
        let payload = json!({
            "error": "invalid_request",
            "error_description": "rejected rt-secret-123",
            "access_token": "at-secret-456",
            "refresh_token": "rt-secret-123"
        });
        let detail = safe_error_detail(Some(&payload), "rt-secret-123");
        assert!(detail.contains("invalid_request"), "{detail}");
        assert!(detail.contains("[REDACTED]"), "{detail}");
        assert!(!detail.contains("rt-secret-123"), "{detail}");
        assert!(!detail.contains("at-secret-456"), "{detail}");
    }
}
