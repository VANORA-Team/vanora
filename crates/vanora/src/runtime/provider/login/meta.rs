//! Meta Muse device-code login and Model API key mint.

use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde_json::{Value, json};

use super::support::{
    DevicePoll, http_client, poll_device, post_json, require_string, trusted_http_url,
};
use super::{LoginInteraction, LoginNotice, LoginOptions, oauth_json};

const CLIENT_ID: &str = "1031625952748946";
const DEVICE_AUTHORIZATION_URL: &str = "https://auth.meta.com/oidc/device/authorization/";
const DEVICE_TOKEN_URL: &str = "https://auth.meta.com/oidc/device/token/";
const API_KEY_MINT_URL: &str = "https://api.meta.ai/muse-code/key";
const API_KEY_LIFETIME_MS: u128 = 24 * 60 * 60 * 1000;

pub(super) async fn login(
    interaction: &LoginInteraction,
    _options: &LoginOptions,
) -> Result<Value> {
    let client = http_client()?;
    let (status, payload) = post_json(
        &client,
        DEVICE_AUTHORIZATION_URL,
        &json!({"client_id": CLIENT_ID}),
        &[("accept", "application/json".to_owned())],
        interaction.cancellation(),
    )
    .await?;
    if !(200..300).contains(&status) {
        bail!(
            "Meta device authorization failed with status {status}. {}",
            error_detail(&payload)
        );
    }
    let device_code = require_string(&payload, "device_code")?;
    let user_code = require_string(&payload, "user_code")?;
    let verification_uri = payload
        .get("verification_uri_complete")
        .and_then(Value::as_str)
        .and_then(|value| trusted_http_url(Some(value)))
        .or_else(|| {
            payload
                .get("verification_uri")
                .and_then(Value::as_str)
                .and_then(|value| trusted_http_url(Some(value)))
        })
        .context("Invalid Meta device authorization response: missing verification URI")?;
    let interval = positive_number(&payload, "interval");
    let expires_in = positive_number(&payload, "expires_in");
    interaction.notify(LoginNotice::DeviceCode {
        user_code: user_code.clone(),
        verification_uri,
        expires_in_seconds: expires_in.map(|value| value.round() as u64),
    });

    let identity_token = poll_device(
        interaction,
        interval,
        expires_in,
        true,
        "Meta device login timed out",
        || async {
            let (status, payload) = post_json(
                &client,
                DEVICE_TOKEN_URL,
                &json!({
                    "grant_type": "urn:ietf:params:oauth:grant-type:device_code",
                    "device_code": device_code,
                    "client_id": CLIENT_ID,
                }),
                &[("accept", "application/json".to_owned())],
                interaction.cancellation(),
            )
            .await?;
            if (200..300).contains(&status)
                && let Some(access) = payload
                    .get("access_token")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
            {
                return Ok(DevicePoll::Complete(access.to_owned()));
            }
            match payload.get("error").and_then(Value::as_str) {
                Some("authorization_pending") => Ok(DevicePoll::Pending),
                Some("slow_down") => {
                    Ok(DevicePoll::SlowDown(positive_number(&payload, "interval")))
                }
                Some("access_denied") => {
                    Ok(DevicePoll::Failed("Meta login was denied.".to_owned()))
                }
                Some("expired_token") => Ok(DevicePoll::Failed(
                    "Meta device authorization expired. Please restart login.".to_owned(),
                )),
                Some(_) | None => Ok(DevicePoll::Failed(format!(
                    "Meta device token request failed with status {status}. {}",
                    error_detail(&payload)
                ))),
            }
        },
    )
    .await?;

    interaction.notify(LoginNotice::progress("Enabling Meta Model API access..."));
    mint_api_key(&client, &identity_token, interaction).await
}

async fn mint_api_key(
    client: &Client,
    identity_token: &str,
    interaction: &LoginInteraction,
) -> Result<Value> {
    let (status, payload) = post_json(
        client,
        API_KEY_MINT_URL,
        &json!({}),
        &[
            ("accept", "application/json".to_owned()),
            ("authorization", format!("Bearer {identity_token}")),
            ("x-api-version", "1.0.0".to_owned()),
        ],
        interaction.cancellation(),
    )
    .await?;
    if status == 401 || status == 403 {
        bail!(
            "Meta session expired (status {status}). Run `/login meta` to sign in again.{}",
            error_detail(&payload)
        );
    }
    if !(200..300).contains(&status) {
        bail!(
            "Meta API key mint failed with status {status}. {}",
            error_detail(&payload)
        );
    }
    let api_key = payload
        .get("api_key")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let Some(api_key) = api_key else {
        let action = payload
            .get("action_url")
            .and_then(Value::as_str)
            .and_then(|value| trusted_http_url(Some(value)))
            .map(|url| format!(" Complete setup at {url}"))
            .unwrap_or_default();
        bail!("Meta did not issue an API key.{action}");
    };
    let expires = super::support::now_millis()?
        .saturating_add(API_KEY_LIFETIME_MS)
        .try_into()
        .context("Meta API-key expiry is out of range")?;
    Ok(oauth_json(
        api_key.to_owned(),
        identity_token.to_owned(),
        expires,
    ))
}

fn positive_number(payload: &Value, field: &str) -> Option<f64> {
    payload
        .get(field)
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
}

fn error_detail(payload: &Value) -> String {
    for field in ["error_description", "detail", "message", "error"] {
        if let Some(value) = payload
            .get(field)
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
        {
            return format!(": {}", value.trim());
        }
    }
    String::new()
}
