//! Radius gateway OAuth: browser PKCE and device-code login.

use anyhow::{Context, Result, bail};
use reqwest::Url;
use serde_json::Value;

use super::support::{
    BROWSER_LOGIN_TIMEOUT, CallbackServer, CallbackWait, DevicePoll, constant_time_eq,
    generate_pkce, get_json, http_client, poll_device, post_form, random_hex, trusted_http_url,
    wait_callback_or_manual,
};
use super::{LoginInteraction, LoginNotice, LoginOptions, LoginPrompt, oauth_json};

const DEFAULT_GATEWAY: &str = "https://radius.pi.dev";
const GATEWAY_ENV: &str = "PI_RADIUS_GATEWAY";
const CALLBACK_HOST: &str = "127.0.0.1";
const CALLBACK_PORT: u16 = 1456;
const CALLBACK_PATH: &str = "/oauth/callback";
const CLIENT_ID: &str = "pi-gateway";
const SCOPE: &str = "gateway offline_access";
const EXPIRY_SKEW_MS: u128 = 60_000;
const DEVICE_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:device_code";

pub(super) async fn login(interaction: &LoginInteraction, options: &LoginOptions) -> Result<Value> {
    let gateway = gateway_url(options.radius_gateway.as_deref())?;
    let method = interaction
        .prompt(LoginPrompt::select(
            "Sign in to Radius:",
            &[
                ("browser", "Sign in with browser (recommended)"),
                (
                    "device-code",
                    "Sign in with device code (when signing in from another device)",
                ),
            ],
        ))
        .await?;
    match method.as_str() {
        "browser" => browser_login(&gateway, interaction).await,
        "device-code" => device_code_login(&gateway, interaction).await,
        other => bail!("unknown Radius sign-in method {other:?}"),
    }
}

fn gateway_url(configured: Option<&str>) -> Result<Url> {
    let value = configured
        .map(str::to_owned)
        .or_else(|| std::env::var(GATEWAY_ENV).ok())
        .unwrap_or_else(|| DEFAULT_GATEWAY.to_owned());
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

async fn browser_login(gateway: &Url, interaction: &LoginInteraction) -> Result<Value> {
    let client = http_client()?;
    let discovery_url = gateway
        .join("/v1/oauth")
        .context("construct Radius OAuth discovery URL")?;
    let (status, discovery) = get_json(
        &client,
        discovery_url.as_str(),
        &[("accept", "application/json".to_owned())],
        interaction.cancellation(),
    )
    .await?;
    if !(200..300).contains(&status) {
        bail!(
            "Could not load Radius OAuth config from {gateway}: {status} {}",
            super::support::oauth_error_detail(&discovery)
        );
    }
    let authorization_endpoint = trusted_http_url(
        discovery
            .get("authorizationEndpoint")
            .and_then(Value::as_str),
    )
    .with_context(|| format!("Invalid Radius OAuth config from {gateway}"))?;

    let pkce = generate_pkce();
    let state = random_hex(16);
    let callback = CallbackServer::start(
        CALLBACK_HOST,
        CALLBACK_PORT,
        CALLBACK_PATH,
        None,
        Some(state.clone()),
        BROWSER_LOGIN_TIMEOUT,
    )
    .await?;
    let redirect_uri = callback.redirect_uri.clone();
    let mut authorize =
        Url::parse(&authorization_endpoint).context("parse Radius authorization endpoint")?;
    authorize
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", CLIENT_ID)
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("scope", SCOPE)
        .append_pair("code_challenge", &pkce.challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("handoff", "url")
        .append_pair("state", &state);
    interaction.notify(LoginNotice::progress(format!(
        "Listening for OAuth callback on {redirect_uri}"
    )));
    interaction.notify(LoginNotice::AuthUrl {
        url: authorize.to_string(),
        instructions: Some("Continue in your browser.".to_owned()),
    });

    let wait = wait_callback_or_manual(
        interaction,
        Some(callback),
        "Complete sign-in in your browser, or paste the authorization code / redirect URL here:",
        Some(&redirect_uri),
    )
    .await?;
    let code = match wait {
        CallbackWait::Callback(callback) => callback.code,
        CallbackWait::Manual(input) => parse_code(&input, &state)?,
    };
    let token_url = gateway
        .join("/v1/oauth/token")
        .context("construct Radius OAuth token URL")?;
    let (status, payload) = post_form(
        &client,
        token_url.as_str(),
        &[
            ("grant_type", "authorization_code".to_owned()),
            ("client_id", CLIENT_ID.to_owned()),
            ("redirect_uri", redirect_uri),
            ("code", code),
            ("code_verifier", pkce.verifier),
        ],
        &[("accept", "application/json".to_owned())],
        interaction.cancellation(),
    )
    .await?;
    if !(200..300).contains(&status) {
        bail!(
            "Radius OAuth token request failed: {status}. {}",
            super::support::oauth_error_detail(&payload)
        );
    }
    credential_from_token(&payload)
}

async fn device_code_login(gateway: &Url, interaction: &LoginInteraction) -> Result<Value> {
    let client = http_client()?;
    let device_url = gateway
        .join("/v1/oauth/device")
        .context("construct Radius OAuth device URL")?;
    let token_url = gateway
        .join("/v1/oauth/token")
        .context("construct Radius OAuth token URL")?;
    let (status, payload) = post_form(
        &client,
        device_url.as_str(),
        &[
            ("client_id", CLIENT_ID.to_owned()),
            ("scope", SCOPE.to_owned()),
        ],
        &[("accept", "application/json".to_owned())],
        interaction.cancellation(),
    )
    .await?;
    if !(200..300).contains(&status) {
        bail!(
            "Radius OAuth device authorization failed: {status}. {}",
            super::support::oauth_error_detail(&payload)
        );
    }
    let device_code = payload
        .get("device_code")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .context("Radius OAuth device authorization response is missing device_code")?;
    let user_code = payload
        .get("user_code")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .context("Radius OAuth device authorization response is missing user_code")?;
    let verification_uri =
        trusted_http_url(payload.get("verification_uri").and_then(Value::as_str))
            .context("Untrusted verification_uri in Radius OAuth device authorization response")?;
    let interval = payload.get("interval").and_then(Value::as_f64);
    let expires_in = payload
        .get("expires_in")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
        .context("Radius OAuth device authorization response is missing expires_in")?;
    interaction.notify(LoginNotice::DeviceCode {
        user_code: user_code.to_owned(),
        verification_uri,
        expires_in_seconds: Some(expires_in.round() as u64),
    });

    poll_device(
        interaction,
        interval,
        Some(expires_in),
        false,
        "Radius device authorization timed out",
        || async {
            let (status, payload) = post_form(
                &client,
                token_url.as_str(),
                &[
                    ("grant_type", DEVICE_GRANT_TYPE.to_owned()),
                    ("client_id", CLIENT_ID.to_owned()),
                    ("device_code", device_code.to_owned()),
                ],
                &[("accept", "application/json".to_owned())],
                interaction.cancellation(),
            )
            .await?;
            if (200..300).contains(&status) {
                return credential_from_token(&payload).map(DevicePoll::Complete);
            }
            match payload.get("error").and_then(Value::as_str) {
                Some("authorization_pending") => Ok(DevicePoll::Pending),
                Some("slow_down") => Ok(DevicePoll::SlowDown(None)),
                Some("expired_token") => Ok(DevicePoll::Failed(
                    "Device authorization expired.".to_owned(),
                )),
                Some("access_denied") => Ok(DevicePoll::Failed(
                    "Device authorization was denied.".to_owned(),
                )),
                _ => Ok(DevicePoll::Failed(format!(
                    "Radius OAuth token request failed: {status}. {}",
                    super::support::oauth_error_detail(&payload)
                ))),
            }
        },
    )
    .await
}

pub(super) fn parse_code(input: &str, expected_state: &str) -> Result<String> {
    let value = input.trim();
    if value.is_empty() {
        bail!("Missing authorization code");
    }
    let url = if let Ok(url) = Url::parse(value) {
        url
    } else if value.contains("code=") || value.contains("state=") {
        Url::parse(&format!("http://localhost?{value}")).context("Missing authorization code")?
    } else {
        bail!("Missing OAuth state");
    };
    if let Some(error) = url
        .query_pairs()
        .find(|(key, _)| key == "error")
        .map(|(_, value)| value.to_string())
        .filter(|value| !value.is_empty())
    {
        bail!("Radius authorization failed: {error}");
    }
    let state = url
        .query_pairs()
        .find(|(key, _)| key == "state")
        .map(|(_, value)| value.to_string())
        .filter(|value| !value.is_empty())
        .context("Missing OAuth state")?;
    if expected_state.is_empty() || !constant_time_eq(&state, expected_state) {
        bail!("OAuth state mismatch");
    }
    url.query_pairs()
        .find(|(key, _)| key == "code")
        .map(|(_, value)| value.to_string())
        .filter(|value| !value.is_empty())
        .context("Missing authorization code")
}

fn credential_from_token(payload: &Value) -> Result<Value> {
    let access = payload
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .context("Radius OAuth token response has no access_token")?;
    let refresh = payload
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .context("Radius OAuth token response has no refresh_token")?;
    let expires_in = payload
        .get("expires_in")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
        .context("Radius OAuth token response has invalid expires_in")?;
    let mut credential = oauth_json(
        access.to_owned(),
        refresh.to_owned(),
        super::support::expiry_millis(expires_in, EXPIRY_SKEW_MS)?,
    );
    if let Some(scope) = payload.get("scope") {
        credential
            .as_object_mut()
            .expect("OAuth credential is an object")
            .insert("scope".to_owned(), scope.clone());
    }
    Ok(credential)
}
