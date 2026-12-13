//! Sign in with ChatGPT: OpenAI's dynamic public client and Responses API token sharing.

use anyhow::{Context, Result, bail};
use reqwest::Url;
use serde_json::{Map, Value, json};

use super::support::{
    BROWSER_LOGIN_TIMEOUT, CallbackServer, CallbackWait, constant_time_eq, expiry_millis,
    generate_pkce, http_client, open_browser, post_form, random_base64url, require_string,
    wait_callback_or_manual,
};
use super::{LoginInteraction, LoginNotice, LoginOptions};

const DYNAMIC_CLIENT_ID: &str = "dynamic_agent_client";
const AGENT_NAME_HINT: &str = "Vanora";
const AUTHORIZE_URL: &str = "https://auth.openai.com/api/accounts/authorize";
const TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
const RESOURCE: &str = "https://api.openai.com/v1";
const CALLBACK_PORT: u16 = 1455;
const CALLBACK_PATH: &str = "/auth/callback";
const REDIRECT_URI: &str = "http://127.0.0.1:1455/auth/callback";
const DIRECT_TOKEN_SCOPE: &str = "chatgpt.tokens.use.direct";
const SCOPE: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const EXPIRY_MARGIN_MS: u128 = 3 * 60 * 1000;

pub(super) async fn login(interaction: &LoginInteraction, options: &LoginOptions) -> Result<Value> {
    let host_id = agent_host_id(options.device_id.as_deref())?;
    let pkce = generate_pkce();
    let state = random_base64url(32);
    let nonce = random_base64url(32);
    let host = options.callback_host();
    let callback = CallbackServer::start(
        &host,
        CALLBACK_PORT,
        CALLBACK_PATH,
        Some("127.0.0.1"),
        Some(state.clone()),
        BROWSER_LOGIN_TIMEOUT,
    )
    .await
    .with_context(|| {
        format!(
            "Port {CALLBACK_PORT} is in use, probably by an unfinished login in another Pi or Vanora session. Cancel that login and try again."
        )
    })?;

    let authorize = authorization_url(&pkce.challenge, &state, &nonce, &host_id);
    interaction.notify(LoginNotice::AuthUrl {
        url: authorize.clone(),
        instructions: Some(
            "Complete sign-in in your browser. If the callback does not complete, paste the final redirect URL here."
                .to_owned(),
        ),
    });
    if options.open_browser {
        open_browser(&authorize);
    }

    let wait = wait_callback_or_manual(
        interaction,
        Some(callback),
        "Complete login in your browser, or paste the final redirect URL here:",
        Some(REDIRECT_URI),
    )
    .await?;
    let (code, issued_client_id) = match wait {
        CallbackWait::Callback(callback) => {
            let client_id = callback.client_id.context(
                "OpenAI OAuth registration callback did not contain an issued client ID",
            )?;
            (callback.code, client_id)
        }
        CallbackWait::Manual(input) => parse_manual_callback(&input, &state)?,
    };
    interaction.notify(LoginNotice::progress(
        "Exchanging authorization code for tokens...",
    ));
    exchange_code(
        TOKEN_URL,
        &code,
        &pkce.verifier,
        &issued_client_id,
        interaction,
    )
    .await
}

fn authorization_url(challenge: &str, state: &str, nonce: &str, host_id: &str) -> String {
    let mut url = Url::parse(AUTHORIZE_URL).expect("OpenAI authorize URL is valid");
    url.query_pairs_mut()
        .append_pair("client_id", DYNAMIC_CLIENT_ID)
        .append_pair("agent_name_hint", AGENT_NAME_HINT)
        .append_pair("ext_agent_host_id", host_id)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", REDIRECT_URI)
        .append_pair("resource", RESOURCE)
        .append_pair("scope", SCOPE)
        .append_pair("state", state)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("nonce", nonce);
    url.to_string()
}

pub(super) fn parse_manual_callback(input: &str, expected_state: &str) -> Result<(String, String)> {
    let url = Url::parse(input.trim()).context("Paste the full callback URL from the browser")?;
    let expected = Url::parse(REDIRECT_URI).expect("OpenAI redirect URI is valid");
    if url.scheme() != expected.scheme()
        || url.path() != expected.path()
        || url.host_str() != expected.host_str()
        || url.port_or_known_default() != expected.port_or_known_default()
    {
        bail!("The pasted callback URL must start with {REDIRECT_URI}");
    }
    if let Some(error) = url
        .query_pairs()
        .find(|(key, _)| key == "error")
        .map(|(_, value)| value.to_string())
    {
        bail!("ChatGPT authorization failed: {error}");
    }
    let code = url
        .query_pairs()
        .find(|(key, _)| key == "code")
        .map(|(_, value)| value.to_string())
        .filter(|value| !value.is_empty())
        .context("Missing authorization code")?;
    let state = url
        .query_pairs()
        .find(|(key, _)| key == "state")
        .map(|(_, value)| value.to_string())
        .filter(|value| !value.is_empty())
        .context("Missing OAuth state")?;
    if expected_state.is_empty() || !constant_time_eq(&state, expected_state) {
        bail!("OAuth state mismatch");
    }
    let client_id = url
        .query_pairs()
        .find(|(key, _)| key == "client_id")
        .map(|(_, value)| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .context("OpenAI OAuth registration callback did not contain an issued client ID")?;
    Ok((code, client_id))
}

fn agent_host_id(device_id: Option<&str>) -> Result<String> {
    let device_id = device_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .context("Sign in with ChatGPT requires a device ID (UUID) for this installation")?;
    let parsed = uuid::Uuid::parse_str(device_id).with_context(
        || "Sign in with ChatGPT requires a device ID (UUID) for this installation",
    )?;
    Ok(format!("urn:uuid:{}", parsed.hyphenated()))
}

pub(super) async fn exchange_code(
    token_url: &str,
    code: &str,
    verifier: &str,
    client_id: &str,
    interaction: &LoginInteraction,
) -> Result<Value> {
    let client = http_client()?;
    let (status, payload) = post_form(
        &client,
        token_url,
        &[
            ("grant_type", "authorization_code".to_owned()),
            ("client_id", client_id.to_owned()),
            ("code", code.to_owned()),
            ("code_verifier", verifier.to_owned()),
            ("redirect_uri", REDIRECT_URI.to_owned()),
            ("resource", RESOURCE.to_owned()),
        ],
        &[("accept", "application/json".to_owned())],
        interaction.cancellation(),
    )
    .await?;
    if !(200..300).contains(&status) {
        bail!(
            "OpenAI OAuth token request failed (status {status}). {}",
            super::support::oauth_error_detail(&payload)
        );
    }
    if payload
        .get("id_token")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .is_none()
    {
        bail!("OpenAI OAuth token response did not contain an ID token");
    }
    credential_from_token(&payload, client_id)
}

fn credential_from_token(payload: &Value, client_id: &str) -> Result<Value> {
    let access = require_string(payload, "access_token")?;
    let refresh = require_string(payload, "refresh_token")?;
    let scope = require_string(payload, "scope")?;
    let scopes = scope.split_whitespace().collect::<Vec<_>>();
    if !scopes.contains(&DIRECT_TOKEN_SCOPE) {
        bail!("OpenAI OAuth grant did not include {DIRECT_TOKEN_SCOPE}");
    }
    let expires_in = payload
        .get("expires_in")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
        .context("OpenAI OAuth token response has invalid expires_in")?;
    let mut credential = Map::new();
    credential.insert("type".to_owned(), Value::String("oauth".to_owned()));
    credential.insert("access".to_owned(), Value::String(access));
    credential.insert("refresh".to_owned(), Value::String(refresh));
    credential.insert(
        "expires".to_owned(),
        Value::from(expiry_millis(expires_in, EXPIRY_MARGIN_MS)?),
    );
    credential.insert("clientId".to_owned(), Value::String(client_id.to_owned()));
    credential.insert(
        "scopes".to_owned(),
        Value::Array(scopes.into_iter().map(|scope| json!(scope)).collect()),
    );
    Ok(Value::Object(credential))
}
