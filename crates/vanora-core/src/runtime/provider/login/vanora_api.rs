//! Browser and device-code sign-in for the Vanora API OIDC client.

use anyhow::{Context, Result, bail};
use reqwest::Url;
use serde_json::Value;

use super::super::vanora_api::{self, TokenResponse};
use super::support::{
    BROWSER_LOGIN_TIMEOUT, CallbackServer, CallbackWait, DevicePoll, constant_time_eq,
    generate_pkce, http_client, oauth_error_detail, open_browser, poll_device, post_form,
    random_hex, require_string, require_trusted_http_url, wait_callback_or_manual,
};
use super::{LoginInteraction, LoginNotice, LoginOptions, LoginPrompt, oauth_json};

const SCOPE: &str = "openid offline_access";
const DEVICE_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:device_code";
const CALLBACK_HOST: &str = "127.0.0.1";
const CALLBACK_PORT: u16 = 1456;
const CALLBACK_PATH: &str = "/oauth/callback";
const REDIRECT_URI: &str = "http://127.0.0.1:1456/oauth/callback";

pub(super) async fn login(interaction: &LoginInteraction, options: &LoginOptions) -> Result<Value> {
    let method = interaction
        .prompt(LoginPrompt::select(
            "Choose how to sign in to Vanora API",
            &[
                ("browser", "Sign in with browser (default)"),
                ("device_code", "Sign in with a device code"),
            ],
        ))
        .await?;
    match method.as_str() {
        "browser" => browser_login(interaction, options).await,
        "device_code" => {
            device_code_login(
                &vanora_api::device_authorization_url(),
                &vanora_api::token_url(),
                interaction,
            )
            .await
        }
        other => bail!("unknown Vanora API login method {other:?}"),
    }
}

async fn browser_login(interaction: &LoginInteraction, options: &LoginOptions) -> Result<Value> {
    let client = http_client()?;
    let pkce = generate_pkce();
    let state = random_hex(16);
    // The callback listener does not depend on who opens the browser: a Core
    // signs in for a terminal on its machine, which opens the page itself,
    // and the browser's redirect still reaches this loopback listener. When
    // the browser runs elsewhere, or the port is taken, the pasted callback
    // URL completes the sign-in instead.
    let callback = CallbackServer::start(
        CALLBACK_HOST,
        CALLBACK_PORT,
        CALLBACK_PATH,
        None,
        Some(state.clone()),
        BROWSER_LOGIN_TIMEOUT,
    )
    .await
    .ok();
    let client_id = vanora_api::client_id();
    let mut authorize = Url::parse(&vanora_api::authorization_url())?;
    authorize
        .query_pairs_mut()
        .append_pair("client_id", &client_id)
        .append_pair("redirect_uri", REDIRECT_URI)
        .append_pair("response_type", "code")
        .append_pair("scope", SCOPE)
        .append_pair("state", &state)
        .append_pair("code_challenge", &pkce.challenge)
        .append_pair("code_challenge_method", "S256");
    let authorize = authorize.to_string();
    interaction.notify(LoginNotice::AuthUrl {
        url: authorize.clone(),
        instructions: Some("Sign in to your Vanora account in the browser.".to_owned()),
    });
    if options.open_browser {
        open_browser(&authorize);
    }
    let code = match wait_callback_or_manual(
        interaction,
        callback,
        "After signing in, paste the full callback URL if the browser cannot reach Vanora:",
        Some(REDIRECT_URI),
    )
    .await?
    {
        CallbackWait::Callback(callback) => callback.code,
        CallbackWait::Manual(input) => parse_manual_callback(&input, &state)?,
    };
    let (status, payload) = post_form(
        &client,
        &vanora_api::token_url(),
        &[
            ("grant_type", "authorization_code".to_owned()),
            ("client_id", client_id.clone()),
            ("redirect_uri", REDIRECT_URI.to_owned()),
            ("code", code),
            ("code_verifier", pkce.verifier),
        ],
        &[("accept", "application/json".to_owned())],
        interaction.cancellation(),
    )
    .await?;
    if !(200..300).contains(&status) {
        bail!("Vanora API OAuth token exchange failed (HTTP {status})");
    }
    credential_from_token(payload)
}

pub(super) async fn device_code_login(
    device_url: &str,
    token_url: &str,
    interaction: &LoginInteraction,
) -> Result<Value> {
    let client = http_client()?;
    let client_id = vanora_api::client_id();
    let headers = [("accept", "application/json".to_owned())];
    let (status, payload) = post_form(
        &client,
        device_url,
        &[
            ("client_id", client_id.clone()),
            ("scope", SCOPE.to_owned()),
        ],
        &headers,
        interaction.cancellation(),
    )
    .await?;
    if !(200..300).contains(&status) {
        bail!(
            "Vanora API device authorization failed (HTTP {status}). {}",
            oauth_error_detail(&payload)
        );
    }

    let device_code = require_string(&payload, "device_code")?;
    let user_code = require_string(&payload, "user_code")?;
    let verification_uri = require_trusted_http_url(&payload, "verification_uri")?;
    let expires_in = payload
        .get("expires_in")
        .and_then(Value::as_u64)
        .filter(|&seconds| seconds > 0)
        .context("Vanora API device authorization has invalid expires_in")?;
    let interval = payload.get("interval").and_then(Value::as_f64);
    interaction.notify(LoginNotice::DeviceCode {
        user_code,
        verification_uri,
        expires_in_seconds: Some(expires_in),
    });

    let fields = [
        ("grant_type", DEVICE_GRANT_TYPE.to_owned()),
        ("client_id", client_id.clone()),
        ("device_code", device_code),
    ];
    poll_device(
        interaction,
        interval,
        Some(expires_in as f64),
        true,
        "Vanora API device authorization timed out",
        || async {
            let (status, payload) = post_form(
                &client,
                token_url,
                &fields,
                &headers,
                interaction.cancellation(),
            )
            .await?;
            if (200..300).contains(&status) {
                return credential_from_token(payload).map(DevicePoll::Complete);
            }
            match payload.get("error").and_then(Value::as_str) {
                Some("authorization_pending") => Ok(DevicePoll::Pending),
                Some("slow_down") => Ok(DevicePoll::SlowDown(None)),
                Some("expired_token") => Ok(DevicePoll::Failed(
                    "Vanora API device code expired".to_owned(),
                )),
                Some("access_denied") => Ok(DevicePoll::Failed(
                    "Vanora API device authorization was denied".to_owned(),
                )),
                _ => Ok(DevicePoll::Failed(format!(
                    "Vanora API device token request failed (HTTP {status}). {}",
                    oauth_error_detail(&payload)
                ))),
            }
        },
    )
    .await
}

fn credential_from_token(payload: Value) -> Result<Value> {
    let token: TokenResponse =
        serde_json::from_value(payload).context("decode Vanora OAuth token")?;
    let expires = token.expiry_ms()?;
    let refresh = token
        .refresh_token
        .context("Vanora OAuth response has no refresh token")?;
    Ok(oauth_json(token.access_token, refresh, expires))
}

fn parse_manual_callback(input: &str, state: &str) -> Result<String> {
    let mut url = Url::parse(input.trim()).context("paste the full Vanora OAuth callback URL")?;
    let params = url.query_pairs().into_owned().collect::<Vec<_>>();
    url.set_query(None);
    if url.as_str() != REDIRECT_URI {
        bail!("unexpected Vanora OAuth callback URL");
    }
    if state.is_empty()
        || !params.iter().any(|(key, value)| {
            key == "state" && !value.is_empty() && constant_time_eq(value, state)
        })
    {
        bail!("Vanora OAuth callback state does not match");
    }
    if params.iter().any(|(key, _)| key == "error") {
        bail!("Vanora OAuth authorization failed");
    }
    params
        .into_iter()
        .find(|(key, value)| key == "code" && !value.is_empty())
        .map(|(_, value)| value)
        .context("Vanora OAuth callback has no authorization code")
}
