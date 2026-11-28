//! Browser sign-in for the Vanora API OIDC desktop client.

use anyhow::{Context, Result, bail};
use reqwest::Url;
use serde_json::Value;

use super::super::vanora_api::{self, CLIENT_ID, TokenResponse};
use super::support::{
    BROWSER_LOGIN_TIMEOUT, CallbackServer, CallbackWait, constant_time_eq, generate_pkce,
    http_client, open_browser, post_form, random_hex, wait_callback_or_manual,
};
use super::{LoginInteraction, LoginNotice, LoginOptions, oauth_json};

const CALLBACK_HOST: &str = "127.0.0.1";
const CALLBACK_PORT: u16 = 1456;
const CALLBACK_PATH: &str = "/oauth/callback";
const REDIRECT_URI: &str = "http://127.0.0.1:1456/oauth/callback";

pub(super) async fn login(interaction: &LoginInteraction, options: &LoginOptions) -> Result<Value> {
    let client = http_client()?;
    let pkce = generate_pkce();
    let state = random_hex(16);
    let callback = if options.open_browser {
        CallbackServer::start(
            CALLBACK_HOST,
            CALLBACK_PORT,
            CALLBACK_PATH,
            None,
            Some(state.clone()),
            BROWSER_LOGIN_TIMEOUT,
        )
        .await
        .ok()
    } else {
        None
    };
    let mut authorize = Url::parse(vanora_api::AUTHORIZATION_URL)?;
    authorize
        .query_pairs_mut()
        .append_pair("client_id", CLIENT_ID)
        .append_pair("redirect_uri", REDIRECT_URI)
        .append_pair("response_type", "code")
        .append_pair("scope", "openid offline_access")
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
        vanora_api::TOKEN_URL,
        &[
            ("grant_type", "authorization_code".to_owned()),
            ("client_id", CLIENT_ID.to_owned()),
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
