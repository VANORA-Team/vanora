//! Refresh Pi's Anthropic Claude subscription credential.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde_json::Value;

use super::RefreshedToken;

const TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const EXPIRY_SKEW_MS: u128 = 5 * 60 * 1000;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) async fn request_refresh(refresh_token: &str) -> Result<RefreshedToken> {
    let client = Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .context("create HTTP client for Pi Anthropic token refresh")?;
    let response = client
        .post(TOKEN_URL)
        .header(reqwest::header::ACCEPT, "application/json")
        .json(&serde_json::json!({
            "grant_type": "refresh_token",
            "client_id": CLIENT_ID,
            "refresh_token": refresh_token,
        }))
        .send()
        .await
        .context("request Pi Anthropic OAuth token refresh")?;
    let status = response.status();
    let body = response
        .text()
        .await
        .context("read Pi Anthropic OAuth refresh response")?;
    if !status.is_success() {
        bail!(
            "Anthropic token refresh request failed. url={TOKEN_URL}; status={status}; body={body}"
        );
    }
    let payload: Value = serde_json::from_str(&body).with_context(|| {
        format!("Anthropic token refresh returned invalid JSON. url={TOKEN_URL}; body={body}")
    })?;
    let access = require_string(&payload, "access_token")?;
    let refresh = require_string(&payload, "refresh_token")?;
    let expires_in = payload
        .get("expires_in")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
        .context("Anthropic OAuth refresh response has invalid expires_in")?;
    let expires = super::now_millis()?
        .saturating_add((expires_in * 1000.0).round() as u128)
        .saturating_sub(EXPIRY_SKEW_MS)
        .try_into()
        .context("Anthropic OAuth refresh expiry is out of range")?;
    Ok(RefreshedToken::new(access, refresh, expires))
}

fn require_string(payload: &Value, field: &str) -> Result<String> {
    payload
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .with_context(|| format!("Anthropic OAuth refresh response has no {field}"))
}
