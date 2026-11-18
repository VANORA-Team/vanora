//! Kimi Code subscription device-code login.

use anyhow::{Context, Result, bail};
use serde_json::Value;

use super::support::{
    DEVICE_LOGIN_TIMEOUT, DevicePoll, http_client, poll_device, post_form, require_string,
    require_trusted_http_url, trusted_http_url,
};
use super::{LoginInteraction, LoginNotice, LoginOptions, oauth_json};

const CLIENT_ID: &str = "17e5f671-d194-4dfb-9706-5516cb48c098";
const DEFAULT_OAUTH_HOST: &str = "https://auth.kimi.com";
const DEFAULT_POLL_INTERVAL_SECONDS: f64 = 5.0;

pub(super) async fn login(
    interaction: &LoginInteraction,
    _options: &LoginOptions,
) -> Result<Value> {
    let oauth_host = oauth_host();
    let client = http_client()?;
    let (status, payload) = post_form(
        &client,
        &format!("{oauth_host}/api/oauth/device_authorization"),
        &[("client_id", CLIENT_ID.to_owned())],
        &[("accept", "application/json".to_owned())],
        interaction.cancellation(),
    )
    .await?;
    if !(200..300).contains(&status) {
        bail!(
            "Kimi Code device authorization failed with status {status}. {}",
            super::support::oauth_error_detail(&payload)
        );
    }
    let device_code = require_string(&payload, "device_code")?;
    let user_code = require_string(&payload, "user_code")?;
    let verification_uri = require_trusted_http_url(&payload, "verification_uri")?;
    let verification_uri_complete = payload
        .get("verification_uri_complete")
        .and_then(Value::as_str)
        .and_then(|value| trusted_http_url(Some(value)))
        .unwrap_or_else(|| verification_uri.clone());
    let interval = payload
        .get("interval")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(DEFAULT_POLL_INTERVAL_SECONDS);
    let expires_in = payload
        .get("expires_in")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(DEVICE_LOGIN_TIMEOUT.as_secs_f64());
    interaction.notify(LoginNotice::DeviceCode {
        user_code: user_code.clone(),
        verification_uri: verification_uri_complete,
        expires_in_seconds: Some(expires_in.round() as u64),
    });

    poll_device(
        interaction,
        Some(interval),
        Some(expires_in),
        true,
        "Kimi Code device login timed out",
        || async {
            let (status, payload) = post_form(
                &client,
                &format!("{oauth_host}/api/oauth/token"),
                &[
                    ("client_id", CLIENT_ID.to_owned()),
                    ("device_code", device_code.clone()),
                    (
                        "grant_type",
                        "urn:ietf:params:oauth:grant-type:device_code".to_owned(),
                    ),
                ],
                &[("accept", "application/json".to_owned())],
                interaction.cancellation(),
            )
            .await?;
            if status >= 500 {
                return Ok(DevicePoll::Failed(format!(
                    "Kimi Code device token request failed with status {status}"
                )));
            }
            if (200..300).contains(&status)
                && payload.get("access_token").and_then(Value::as_str).is_some()
            {
                return parse_token(&payload, "poll").map(DevicePoll::Complete);
            }
            match payload.get("error").and_then(Value::as_str) {
                Some("authorization_pending") => Ok(DevicePoll::Pending),
                Some("slow_down") => Ok(DevicePoll::SlowDown(
                    payload
                        .get("interval")
                        .and_then(Value::as_f64)
                        .filter(|value| *value > 0.0),
                )),
                Some("expired_token") => Ok(DevicePoll::Failed(
                    "Kimi Code device authorization expired. Please restart login.".to_owned(),
                )),
                Some("access_denied") => {
                    Ok(DevicePoll::Failed("Kimi Code login was denied.".to_owned()))
                }
                Some(error) => {
                    let description = payload
                        .get("error_description")
                        .and_then(Value::as_str)
                        .map(|value| format!(": {value}"))
                        .unwrap_or_default();
                    Ok(DevicePoll::Failed(format!(
                        "Kimi Code device token request failed (status {status}): {error}{description}"
                    )))
                }
                None => Ok(DevicePoll::Failed(format!(
                    "Kimi Code device token request failed (status {status})"
                ))),
            }
        },
    )
    .await
}

fn parse_token(payload: &Value, operation: &str) -> Result<Value> {
    let access = require_string(payload, "access_token")?;
    let refresh = require_string(payload, "refresh_token")?;
    let expires_in = payload
        .get("expires_in")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
        .with_context(|| format!("Kimi Code token {operation} response has invalid expires_in"))?;
    Ok(oauth_json(
        access,
        refresh,
        super::support::expiry_millis(expires_in, 0)?,
    ))
}

fn oauth_host() -> String {
    std::env::var("KIMI_CODE_OAUTH_HOST")
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            std::env::var("KIMI_OAUTH_HOST")
                .ok()
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| DEFAULT_OAUTH_HOST.to_owned())
        .trim_end_matches('/')
        .to_owned()
}
