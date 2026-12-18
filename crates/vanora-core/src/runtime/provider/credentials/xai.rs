//! Refresh Pi's xAI subscription credential.

use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde_json::Value;

use super::RefreshedToken;
use super::endpoints::{xai_client_id, xai_token_url};

const EXPIRY_SKEW_MS: u128 = 5 * 60 * 1000;
const DEFAULT_TOKEN_LIFETIME_SECONDS: f64 = 3600.0;

pub(super) async fn request_refresh(refresh_token: &str) -> Result<RefreshedToken> {
    // Pi's refresh callback passes through the caller's abort signal and does
    // not impose its own request timeout. Keep the timeout policy at the
    // credential resolver boundary rather than adding a second xAI timeout.
    let client = Client::builder()
        .connect_timeout(std::time::Duration::from_secs(5))
        .build()
        .context("create HTTP client for Pi xAI token refresh")?;
    let token_url = xai_token_url();
    let client_id = xai_client_id();
    let response = client
        .post(token_url.as_str())
        .header(reqwest::header::ACCEPT, "application/json")
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", client_id.as_str()),
            ("refresh_token", refresh_token),
        ])
        .send()
        .await
        .context("request Pi xAI OAuth token refresh")?;
    let status = response.status();
    let body: Value = response
        .json()
        .await
        .with_context(|| format!("xAI OAuth returned invalid JSON (HTTP {status})"))?;
    if !status.is_success() {
        let error = body.get("error").and_then(Value::as_str);
        let description = body.get("error_description").and_then(Value::as_str);
        let detail = [error, description]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(": ");
        bail!(
            "xAI OAuth token refresh failed (HTTP {status}){}",
            if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            }
        );
    }
    let access = require_string(&body, "access_token")?;
    let refresh = match body.get("refresh_token") {
        // Pi reuses the previous refresh token only when xAI omits the field.
        // A present but malformed value is a bad response and must not silently
        // keep a token that xAI may have rotated.
        None => refresh_token.to_owned(),
        Some(_) => require_string(&body, "refresh_token")?,
    };
    let expires_in = match body.get("expires_in") {
        None => DEFAULT_TOKEN_LIFETIME_SECONDS,
        Some(value) => value
            .as_f64()
            .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
            .context("Invalid xAI OAuth response field: expires_in")?,
    };
    let expires = super::now_millis()?
        .saturating_add((expires_in * 1000.0).round() as u128)
        .saturating_sub(EXPIRY_SKEW_MS)
        .try_into()
        .context("xAI OAuth refresh expiry is out of range")?;
    Ok(RefreshedToken::new(access, refresh, expires))
}

fn require_string(payload: &Value, field: &str) -> Result<String> {
    payload
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .with_context(|| format!("Invalid xAI OAuth response field: {field}"))
}
