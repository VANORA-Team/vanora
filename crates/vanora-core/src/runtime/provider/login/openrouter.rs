//! OpenRouter PKCE login: exchange an authorization code for a permanent key.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::Url;
use serde_json::{Value, json};

use super::super::credentials::endpoints;
use super::support::{
    CallbackServer, CallbackWait, constant_time_eq, generate_pkce, http_client, post_json,
    random_base64url, random_hex, wait_callback_or_manual,
};
use super::{LoginInteraction, LoginNotice, LoginOptions, oauth_json};

const LOGIN_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const MAX_SAFE_EXPIRY: u64 = 9_007_199_254_740_991;

pub(super) async fn login(interaction: &LoginInteraction, options: &LoginOptions) -> Result<Value> {
    let pkce = generate_pkce();
    let state = random_base64url(32);
    let path = format!("/oauth/callback/{}", random_hex(16));
    let host = options.callback_host();
    let callback =
        CallbackServer::start(&host, 0, &path, None, Some(state.clone()), LOGIN_TIMEOUT).await?;
    let redirect_uri = callback.redirect_uri.clone();
    let mut callback_url = Url::parse(&redirect_uri).context("parse OpenRouter redirect URI")?;
    callback_url.query_pairs_mut().append_pair("state", &state);
    let mut authorize = Url::parse(&endpoints::openrouter_authorize_url())
        .expect("OpenRouter authorize URL is valid");
    authorize
        .query_pairs_mut()
        .append_pair("callback_url", callback_url.as_str())
        .append_pair("code_challenge", &pkce.challenge)
        .append_pair("code_challenge_method", "S256");
    interaction.notify(LoginNotice::progress(format!(
        "Listening for OpenRouter OAuth callback on {redirect_uri}"
    )));
    interaction.notify(LoginNotice::AuthUrl {
        url: authorize.to_string(),
        instructions: Some(
            "Complete sign-in in your browser. If the browser is on another machine, paste the final redirect URL here."
                .to_owned(),
        ),
    });

    let wait = wait_callback_or_manual(
        interaction,
        Some(callback),
        "Complete sign-in in your browser, or paste the final redirect URL here:",
        Some(&redirect_uri),
    )
    .await?;
    let code = match wait {
        CallbackWait::Callback(callback) => callback.code,
        CallbackWait::Manual(input) => parse_code(&input, &state)?,
    };
    interaction.notify(LoginNotice::progress(
        "Exchanging authorization code for an API key...",
    ));
    exchange_code(
        &endpoints::openrouter_token_url(),
        &code,
        &pkce.verifier,
        interaction,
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
        bail!("OpenRouter authorization failed: {error}");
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

pub(super) async fn exchange_code(
    token_url: &str,
    code: &str,
    verifier: &str,
    interaction: &LoginInteraction,
) -> Result<Value> {
    let client = http_client()?;
    let (status, payload) = post_json(
        &client,
        token_url,
        &json!({
            "code": code,
            "code_verifier": verifier,
            "code_challenge_method": "S256",
        }),
        &[
            ("accept", "application/json".to_owned()),
            ("content-type", "application/json".to_owned()),
        ],
        interaction.cancellation(),
    )
    .await?;
    if !(200..300).contains(&status) {
        bail!(
            "OpenRouter OAuth key exchange failed (HTTP {status}). {}",
            super::support::oauth_error_detail(&payload)
        );
    }
    let key = payload
        .get("key")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .context("OpenRouter OAuth response carries no key")?;
    Ok(oauth_json(key.to_owned(), String::new(), MAX_SAFE_EXPIRY))
}
