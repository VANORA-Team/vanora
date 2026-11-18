//! xAI SuperGrok / X Premium device-code login.

use anyhow::{Context, Result, bail};
use reqwest::Url;
use serde_json::Value;

use super::support::{DevicePoll, http_client, poll_device, post_form, require_string};
use super::{LoginInteraction, LoginNotice, LoginOptions, oauth_json};

const CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
const SCOPE: &str = "openid profile email offline_access grok-cli:access api:access";
const DEVICE_CODE_URL: &str = "https://auth.x.ai/oauth2/device/code";
const TOKEN_URL: &str = "https://auth.x.ai/oauth2/token";
const REFRESH_SKEW_MS: u128 = 5 * 60 * 1000;
const DEFAULT_TOKEN_LIFETIME_SECONDS: f64 = 3600.0;

pub(super) async fn login(
    interaction: &LoginInteraction,
    _options: &LoginOptions,
) -> Result<Value> {
    let client = http_client()?;
    let (status, payload) = post_form(
        &client,
        DEVICE_CODE_URL,
        &[
            ("client_id", CLIENT_ID.to_owned()),
            ("scope", SCOPE.to_owned()),
            ("referrer", "pi".to_owned()),
        ],
        &[("accept", "application/json".to_owned())],
        interaction.cancellation(),
    )
    .await?;
    if !(200..300).contains(&status) {
        bail!(
            "xAI OAuth device authorization failed (HTTP {status}). {}",
            super::support::oauth_error_detail(&payload)
        );
    }
    let device_code = require_string(&payload, "device_code")?;
    let user_code = require_string(&payload, "user_code")?;
    let verification_uri = require_https_url(&payload, "verification_uri")?;
    let verification_uri_complete = payload
        .get("verification_uri_complete")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(require_https_value)
        .transpose()?
        .unwrap_or_else(|| verification_uri.clone());
    let interval = payload
        .get("interval")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0);
    let expires_in = payload
        .get("expires_in")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
        .context("Invalid xAI OAuth response field: expires_in")?;
    interaction.notify(LoginNotice::DeviceCode {
        user_code: user_code.clone(),
        verification_uri: verification_uri_complete,
        expires_in_seconds: Some(expires_in.round() as u64),
    });

    poll_device(
        interaction,
        interval,
        Some(expires_in),
        false,
        "xAI device login timed out",
        || async {
            let (status, payload) = post_form(
                &client,
                TOKEN_URL,
                &[
                    (
                        "grant_type",
                        "urn:ietf:params:oauth:grant-type:device_code".to_owned(),
                    ),
                    ("client_id", CLIENT_ID.to_owned()),
                    ("device_code", device_code.clone()),
                ],
                &[("accept", "application/json".to_owned())],
                interaction.cancellation(),
            )
            .await?;
            if (200..300).contains(&status) {
                return credentials_from_token(&payload, None).map(DevicePoll::Complete);
            }
            match payload.get("error").and_then(Value::as_str) {
                Some("authorization_pending") => Ok(DevicePoll::Pending),
                Some("slow_down") => Ok(DevicePoll::SlowDown(
                    payload.get("interval").and_then(Value::as_f64),
                )),
                Some("access_denied" | "authorization_denied") => Ok(DevicePoll::Failed(
                    "xAI device authorization was denied".to_owned(),
                )),
                Some("expired_token") => {
                    Ok(DevicePoll::Failed("xAI device code expired".to_owned()))
                }
                _ => Ok(DevicePoll::Failed(format!(
                    "xAI OAuth device token polling failed (HTTP {status}). {}",
                    super::support::oauth_error_detail(&payload)
                ))),
            }
        },
    )
    .await
}

fn credentials_from_token(payload: &Value, previous_refresh: Option<&str>) -> Result<Value> {
    let access = require_string(payload, "access_token")?;
    let refresh = match payload.get("refresh_token") {
        Some(_) => require_string(payload, "refresh_token")?,
        None => previous_refresh
            .map(str::to_owned)
            .context("Invalid xAI OAuth response field: refresh_token")?,
    };
    let expires_in = match payload.get("expires_in") {
        Some(Value::Null) | None => DEFAULT_TOKEN_LIFETIME_SECONDS,
        Some(value) => value
            .as_f64()
            .filter(|value| value.is_finite() && *value > 0.0)
            .context("Invalid xAI OAuth response field: expires_in")?,
    };
    Ok(oauth_json(
        access,
        refresh,
        super::support::expiry_millis(expires_in, REFRESH_SKEW_MS)?,
    ))
}

fn require_https_url(payload: &Value, field: &str) -> Result<String> {
    let value = require_string(payload, field)?;
    require_https_value(&value)
}

fn require_https_value(value: &str) -> Result<String> {
    let url =
        Url::parse(value).with_context(|| "Untrusted verification URI in xAI OAuth response")?;
    if url.scheme() != "https" {
        bail!("Untrusted verification URI in xAI OAuth response");
    }
    Ok(url.to_string())
}
