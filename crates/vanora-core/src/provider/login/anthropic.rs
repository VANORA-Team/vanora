//! Anthropic (Claude Pro/Max) browser PKCE and copy-code login.

use anyhow::{Context, Result, bail};
use reqwest::Url;
use serde_json::{Value, json};

use super::support::{
    BROWSER_LOGIN_TIMEOUT, CallbackServer, CallbackWait, constant_time_eq, expiry_millis,
    generate_pkce, http_client, open_browser, post_json, random_base64url, require_string,
    wait_callback_or_manual,
};
use super::{LoginInteraction, LoginNotice, LoginOptions, LoginPrompt, oauth_json};

const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const AUTHORIZE_URL: &str = "https://claude.ai/oauth/authorize";
const TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
const CALLBACK_PORT: u16 = 53692;
const CALLBACK_PATH: &str = "/callback";
const COPY_CODE_REDIRECT_URI: &str = "https://platform.claude.com/oauth/code/callback";
const SCOPES: &str = "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";
const EXPIRY_SKEW_MS: u128 = 5 * 60 * 1000;

pub(super) async fn login(interaction: &LoginInteraction, options: &LoginOptions) -> Result<Value> {
    let method = interaction
        .prompt(LoginPrompt::select(
            "Select Anthropic login method:",
            &[
                ("browser", "Browser login (default)"),
                ("copy_code", "Copy code login (headless)"),
            ],
        ))
        .await?;
    match method.as_str() {
        "browser" => browser_login(interaction, options).await,
        "copy_code" => copy_code_login(interaction, options).await,
        other => bail!("unknown Anthropic login method {other:?}"),
    }
}

async fn browser_login(interaction: &LoginInteraction, options: &LoginOptions) -> Result<Value> {
    let pkce = generate_pkce();
    // Use an independent CSPRNG state token so the PKCE verifier is never
    // exposed in the authorization URL, browser history, or callback query.
    let expected_state = random_base64url(32);
    let host = options.callback_host();
    let mut callback = None;
    let mut last_error = None;
    for port in [CALLBACK_PORT, 0] {
        match CallbackServer::start(
            &host,
            port,
            CALLBACK_PATH,
            Some("localhost"),
            Some(expected_state.clone()),
            BROWSER_LOGIN_TIMEOUT,
        )
        .await
        {
            Ok(server) => {
                callback = Some(server);
                break;
            }
            Err(error) => {
                last_error = Some(error);
            }
        }
    }
    let callback = match callback {
        Some(server) => server,
        None => {
            return Err(last_error
                .unwrap_or_else(|| anyhow::anyhow!("bind Anthropic OAuth callback server")));
        }
    };
    let redirect_uri = callback.redirect_uri.clone();

    let authorize = authorization_url(&expected_state, &pkce.challenge, &redirect_uri);
    interaction.notify(LoginNotice::AuthUrl {
        url: authorize.clone(),
        instructions: Some(
            "Complete login in your browser. If the browser is on another machine, paste the final redirect URL here."
                .to_owned(),
        ),
    });
    if options.open_browser {
        open_browser(&authorize);
    }

    let wait = wait_callback_or_manual(
        interaction,
        Some(callback),
        "Complete login in your browser, or paste the authorization code / redirect URL here:",
        Some(&redirect_uri),
    )
    .await?;
    let (code, state) = match wait {
        CallbackWait::Callback(callback) => {
            let returned_state = callback
                .state
                .as_deref()
                .filter(|value| !value.is_empty())
                .context("Missing OAuth state")?;
            if !constant_time_eq(returned_state, &expected_state) {
                bail!("OAuth state mismatch");
            }
            (callback.code, returned_state.to_owned())
        }
        CallbackWait::Manual(input) => parse_manual_authorization(&input, &expected_state)?,
    };
    interaction.notify(LoginNotice::progress(
        "Exchanging authorization code for tokens...",
    ));
    exchange_code(
        TOKEN_URL,
        &code,
        &state,
        &pkce.verifier,
        &redirect_uri,
        interaction,
    )
    .await
}

async fn copy_code_login(interaction: &LoginInteraction, options: &LoginOptions) -> Result<Value> {
    let pkce = generate_pkce();
    let expected_state = random_base64url(32);
    let authorize = authorization_url(&expected_state, &pkce.challenge, COPY_CODE_REDIRECT_URI);
    interaction.notify(LoginNotice::AuthUrl {
        url: authorize.clone(),
        instructions: Some(
            "Complete login in your browser, then copy the code Anthropic shows and paste it here."
                .to_owned(),
        ),
    });
    if options.open_browser {
        open_browser(&authorize);
    }
    let input = interaction
        .prompt(LoginPrompt::ManualCode {
            message: "Paste the code Anthropic shows after you sign in:".to_owned(),
            placeholder: Some("code#state".to_owned()),
        })
        .await?;
    let (code, state) = parse_manual_authorization(&input, &expected_state)?;
    interaction.notify(LoginNotice::progress(
        "Exchanging authorization code for tokens...",
    ));
    exchange_code(
        TOKEN_URL,
        &code,
        &state,
        &pkce.verifier,
        COPY_CODE_REDIRECT_URI,
        interaction,
    )
    .await
}

pub(super) fn authorization_url(state: &str, challenge: &str, redirect_uri: &str) -> String {
    let mut url = Url::parse(AUTHORIZE_URL).expect("Anthropic authorize URL is valid");
    url.query_pairs_mut()
        .append_pair("code", "true")
        .append_pair("client_id", CLIENT_ID)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("scope", SCOPES)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", state);
    url.to_string()
}

pub(super) fn parse_manual_authorization(
    input: &str,
    expected_state: &str,
) -> Result<(String, String)> {
    let parsed = parse_authorization_input(input);
    let returned_state = parsed
        .state
        .as_deref()
        .filter(|value| !value.is_empty())
        .context("Missing OAuth state")?;
    if expected_state.is_empty() || !constant_time_eq(returned_state, expected_state) {
        bail!("OAuth state mismatch");
    }
    let code = parsed
        .code
        .filter(|value| !value.is_empty())
        .context("Missing authorization code")?;
    Ok((code, returned_state.to_owned()))
}

pub(super) struct AuthorizationInput {
    pub code: Option<String>,
    pub state: Option<String>,
}

pub(super) fn parse_authorization_input(input: &str) -> AuthorizationInput {
    let value = input.trim();
    if value.is_empty() {
        return AuthorizationInput {
            code: None,
            state: None,
        };
    }
    if let Ok(url) = Url::parse(value) {
        return AuthorizationInput {
            code: url
                .query_pairs()
                .find(|(key, _)| key == "code")
                .map(|(_, value)| value.to_string())
                .filter(|value| !value.is_empty()),
            state: url
                .query_pairs()
                .find(|(key, _)| key == "state")
                .map(|(_, value)| value.to_string())
                .filter(|value| !value.is_empty()),
        };
    }
    if let Some((code, state)) = value.split_once('#') {
        return AuthorizationInput {
            code: (!code.is_empty()).then(|| code.to_owned()),
            state: (!state.is_empty()).then(|| state.to_owned()),
        };
    }
    if value.contains("code=") || value.contains("state=") {
        let Ok(url) = Url::parse(&format!("http://localhost?{value}")) else {
            return AuthorizationInput {
                code: None,
                state: None,
            };
        };
        return AuthorizationInput {
            code: url
                .query_pairs()
                .find(|(key, _)| key == "code")
                .map(|(_, value)| value.to_string())
                .filter(|value| !value.is_empty()),
            state: url
                .query_pairs()
                .find(|(key, _)| key == "state")
                .map(|(_, value)| value.to_string())
                .filter(|value| !value.is_empty()),
        };
    }
    AuthorizationInput {
        code: Some(value.to_owned()),
        state: None,
    }
}

pub(super) async fn exchange_code(
    token_url: &str,
    code: &str,
    state: &str,
    verifier: &str,
    redirect_uri: &str,
    interaction: &LoginInteraction,
) -> Result<Value> {
    let client = http_client()?;
    let (status, payload) = post_json(
        &client,
        token_url,
        &json!({
            "grant_type": "authorization_code",
            "client_id": CLIENT_ID,
            "code": code,
            "state": state,
            "redirect_uri": redirect_uri,
            "code_verifier": verifier,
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
            "Anthropic token exchange failed with status {status}. {}",
            super::support::oauth_error_detail(&payload)
        );
    }
    let access = require_string(&payload, "access_token")?;
    let refresh = require_string(&payload, "refresh_token")?;
    let expires_in = payload
        .get("expires_in")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
        .context("Anthropic OAuth response has invalid expires_in")?;
    Ok(oauth_json(
        access,
        refresh,
        expiry_millis(expires_in, EXPIRY_SKEW_MS)?,
    ))
}
