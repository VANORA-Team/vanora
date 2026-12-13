//! Refresh Pi's Radius gateway OAuth credential.

use anyhow::{Context, Result, bail};
use reqwest::{Client, Url};
use serde_json::Value;

use super::RefreshedToken;

const DEFAULT_GATEWAY: &str = "https://radius.pi.dev";
const GATEWAY_ENV: &str = "PI_RADIUS_GATEWAY";
const OAUTH_CLIENT_ID: &str = "pi-gateway";
const TOKEN_EXPIRY_SKEW_MS: u128 = 60_000;

pub(super) async fn request_refresh(
    refresh_token: &str,
    gateway: Option<&str>,
) -> Result<RefreshedToken> {
    let gateway = gateway
        .filter(|gateway| !gateway.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| std::env::var(GATEWAY_ENV).ok())
        .unwrap_or_else(|| DEFAULT_GATEWAY.to_owned());
    let gateway = normalize_gateway(&gateway)?;
    let token_url = gateway
        .join("/v1/oauth/token")
        .context("construct Radius OAuth token URL")?;
    let client = Client::builder()
        .connect_timeout(std::time::Duration::from_secs(5))
        .build()
        .context("create HTTP client for Pi Radius token refresh")?;
    let response = client
        .post(token_url.clone())
        .header(reqwest::header::ACCEPT, "application/json")
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", OAUTH_CLIENT_ID),
            ("refresh_token", refresh_token),
        ])
        .send()
        .await
        .context("request Pi Radius OAuth token refresh")?;
    let status = response.status();
    if !status.is_success() {
        // Pi's OAuth helper ignores failures while reading an error body, then
        // falls back to the numeric HTTP status.
        let body = response.text().await.unwrap_or_default();
        let parsed_body = serde_json::from_str::<Value>(&body).ok();
        let oauth_error = parsed_body
            .as_ref()
            .and_then(|payload| payload.get("error"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty());
        let description = parsed_body
            .as_ref()
            .and_then(|payload| payload.get("error_description"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty());
        let detail = match (oauth_error, description) {
            (Some(error), Some(description)) => format!("{error}: {description}"),
            (Some(error), None) => error.to_owned(),
            (None, Some(description)) => description.to_owned(),
            (None, None) if parsed_body.is_none() && !body.is_empty() => {
                super::error_body_excerpt(&body)
            }
            (None, None) => status.as_u16().to_string(),
        };
        bail!("Radius OAuth token request failed: {detail}");
    }

    let body = response
        .text()
        .await
        .context("read Pi Radius OAuth refresh response")?;
    let payload: Value =
        serde_json::from_str(&body).context("parse Pi Radius OAuth refresh response JSON")?;

    let access = require_string(&payload, "access_token")?;
    let refresh = require_string(&payload, "refresh_token")?;
    let expires_in = payload
        .get("expires_in")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
        .context("Radius OAuth refresh response has invalid expires_in")?;
    let expires = super::now_millis()?
        .saturating_add((expires_in * 1000.0).round() as u128)
        .saturating_sub(TOKEN_EXPIRY_SKEW_MS)
        .try_into()
        .context("Radius OAuth refresh expiry is out of range")?;
    let mut token = RefreshedToken::new(access, refresh, expires);
    if let Some(scope) = payload.get("scope") {
        token.fields.insert("scope".to_owned(), scope.clone());
    } else {
        // Pi returns a fresh OAuth credential, so an omitted optional scope
        // does not carry forward a value from the credential being refreshed.
        token.remove_fields.push("scope".to_owned());
    }
    Ok(token)
}

fn normalize_gateway(value: &str) -> Result<Url> {
    let value = value.trim();
    let value = if value
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("http://"))
        || value
            .get(..8)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
    {
        value.to_owned()
    } else {
        format!("https://{value}")
    };
    let url = Url::parse(value.trim_end_matches('/'))
        .with_context(|| format!("invalid Radius gateway URL: {value}"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        bail!("Radius gateway URL must use http or https and include a host");
    }
    Ok(url)
}

fn require_string(payload: &Value, field: &str) -> Result<String> {
    payload
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .with_context(|| format!("Radius OAuth refresh response has no {field}"))
}
