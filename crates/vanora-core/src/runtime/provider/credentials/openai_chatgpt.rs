//! Sign in with ChatGPT OAuth refresh used by Pi's `openai` credential.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde_json::Value;

use super::endpoints::{openai_oauth_resource, openai_oauth_token_url};

const DIRECT_TOKEN_SCOPE: &str = "chatgpt.tokens.use.direct";
const EXPIRY_MARGIN: Duration = Duration::from_secs(3 * 60);
const TOKEN_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

pub(super) struct RefreshedCredential {
    pub(super) access: String,
    pub(super) refresh: String,
    pub(super) expires: u64,
    pub(super) scopes: Vec<String>,
}

pub(super) async fn request_refresh(
    refresh_token: &str,
    client_id: &str,
) -> Result<RefreshedCredential> {
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(TOKEN_REQUEST_TIMEOUT)
        .build()
        .context("create HTTP client for Pi ChatGPT token refresh")?;
    let token_url = openai_oauth_token_url();
    let resource = openai_oauth_resource();
    let response = client
        .post(token_url.as_str())
        .header(reqwest::header::ACCEPT, "application/json")
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", client_id),
            ("refresh_token", refresh_token),
            ("resource", resource.as_str()),
        ])
        .send()
        .await
        .context("request Pi ChatGPT OAuth token refresh")?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        let detail = if body.is_empty() {
            status.to_string()
        } else {
            format!("{status}: {}", super::error_body_excerpt(&body))
        };
        bail!("OpenAI OAuth token request failed ({detail})");
    }
    let payload: Value = response
        .json()
        .await
        .context("parse Pi ChatGPT OAuth token refresh response")?;
    if !payload.is_object() {
        bail!("OpenAI OAuth token response must be an object");
    }

    let access = require_token_string(&payload, "access_token")?;
    let refresh = require_token_string(&payload, "refresh_token")?;
    let scope = require_token_string(&payload, "scope")?;
    let expires_in = payload
        .get("expires_in")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
        .context("OpenAI OAuth token response has invalid expires_in")?;
    let scopes = scope
        .split_whitespace()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if !scopes.iter().any(|scope| scope == DIRECT_TOKEN_SCOPE) {
        bail!("OpenAI OAuth grant did not include {DIRECT_TOKEN_SCOPE}");
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("read system clock for Pi ChatGPT OAuth credential")?;
    let now_millis = now.as_millis();
    let lifetime_millis = (expires_in * 1000.0).round() as u128;
    let expiry_margin_millis = EXPIRY_MARGIN.as_millis();
    let expires = now_millis
        .saturating_add(lifetime_millis)
        .saturating_sub(expiry_margin_millis)
        .try_into()
        .context("OpenAI OAuth refresh expiry is out of range")?;

    Ok(RefreshedCredential {
        access: access.to_owned(),
        refresh: refresh.to_owned(),
        expires,
        scopes,
    })
}

fn require_token_string<'a>(payload: &'a Value, field: &str) -> Result<&'a str> {
    payload
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .with_context(|| format!("OpenAI OAuth token response has invalid {field}"))
}
