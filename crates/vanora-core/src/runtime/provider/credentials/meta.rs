//! Re-mint the short-lived Meta API key from Pi's stored identity token.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::{Client, Url};
use serde_json::Value;

use super::RefreshedToken;

const API_KEY_MINT_URL: &str = "https://api.meta.ai/muse-code/key";
const API_KEY_LIFETIME_MS: u128 = 24 * 60 * 60 * 1000;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) async fn request_refresh(identity_token: &str) -> Result<RefreshedToken> {
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(REQUEST_TIMEOUT)
        .build()
        .context("create HTTP client for Pi Meta API-key mint")?;
    let response = client
        .post(API_KEY_MINT_URL)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {identity_token}"),
        )
        .header("x-api-version", "1.0.0")
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body("{}")
        .send()
        .await
        .context("request Pi Meta API-key mint")?;
    let status = response.status();
    // Pi's readJson helper treats a body read or JSON parse failure as a
    // missing payload, then reports the HTTP status (or missing api_key).
    let payload = response
        .text()
        .await
        .ok()
        .and_then(|body| serde_json::from_str::<Value>(&body).ok());
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        bail!(
            "Meta session expired (status {status}). Run `/login meta` to sign in again.{}",
            error_detail(payload.as_ref())
        );
    }
    if !status.is_success() {
        bail!(
            "Meta API key mint failed with status {status}{}",
            error_detail(payload.as_ref())
        );
    }
    let payload = payload.unwrap_or(Value::Null);
    let access = payload
        .get("api_key")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let Some(access) = access else {
        let action = trusted_action_url(&payload)
            .map(|url| format!(" Complete setup at {url}"))
            .unwrap_or_default();
        bail!("Meta did not issue an API key.{action}");
    };
    let expires = super::now_millis()?
        .saturating_add(API_KEY_LIFETIME_MS)
        .try_into()
        .context("Meta API-key expiry is out of range")?;
    Ok(RefreshedToken::retaining_refresh(
        access.to_owned(),
        expires,
    ))
}

fn error_detail(payload: Option<&Value>) -> String {
    for field in ["error_description", "detail", "message", "error"] {
        if let Some(value) = payload
            .and_then(|payload| payload.get(field))
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
        {
            return format!(": {}", value.trim());
        }
    }
    String::new()
}

fn trusted_action_url(payload: &Value) -> Option<String> {
    let raw = payload.get("action_url")?.as_str()?;
    let url = Url::parse(raw).ok()?;
    matches!(url.scheme(), "http" | "https")
        .then(|| url.host_str())
        .flatten()?;
    Some(url.to_string())
}
