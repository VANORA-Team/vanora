//! OpenAI Codex ChatGPT OAuth: browser PKCE and device-code login.

use anyhow::{Context, Result, bail};
use reqwest::Url;
use serde_json::{Value, json};

use super::anthropic::parse_authorization_input;
use super::support::{
    BROWSER_LOGIN_TIMEOUT, CallbackServer, CallbackWait, DEVICE_LOGIN_TIMEOUT, DevicePoll,
    constant_time_eq, generate_pkce, http_client, jwt_claim_string, open_browser, poll_device,
    post_form, post_json, random_hex, require_string, wait_callback_or_manual,
};
use super::{LoginInteraction, LoginNotice, LoginOptions, LoginPrompt, oauth_json};

const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
const TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
const CALLBACK_PORT: u16 = 1455;
const CALLBACK_PATH: &str = "/auth/callback";
const DEVICE_USER_CODE_URL: &str = "https://auth.openai.com/api/accounts/deviceauth/usercode";
const DEVICE_TOKEN_URL: &str = "https://auth.openai.com/api/accounts/deviceauth/token";
const DEVICE_VERIFICATION_URI: &str = "https://auth.openai.com/codex/device";
const DEVICE_REDIRECT_URI: &str = "https://auth.openai.com/deviceauth/callback";
const SCOPE: &str = "openid profile email offline_access";
const JWT_CLAIM_PATH: [&str; 2] = ["https://api.openai.com/auth", "chatgpt_account_id"];

pub(super) async fn login(interaction: &LoginInteraction, options: &LoginOptions) -> Result<Value> {
    let method = interaction
        .prompt(LoginPrompt::select(
            "Select OpenAI Codex login method:",
            &[
                ("browser", "Browser login (default)"),
                ("device_code", "Device code login (headless)"),
            ],
        ))
        .await?;
    match method.as_str() {
        "browser" => browser_login(interaction, options).await,
        "device_code" => device_code_login(interaction).await,
        other => bail!("unknown OpenAI Codex login method {other:?}"),
    }
}

async fn browser_login(interaction: &LoginInteraction, options: &LoginOptions) -> Result<Value> {
    let pkce = generate_pkce();
    let state = random_hex(16);
    let host = options.callback_host();
    let callback = CallbackServer::start(
        &host,
        CALLBACK_PORT,
        CALLBACK_PATH,
        Some("localhost"),
        Some(state.clone()),
        BROWSER_LOGIN_TIMEOUT,
    )
    .await
    .with_context(|| {
        format!(
            "Port {CALLBACK_PORT} is unavailable for the OpenAI Codex OAuth callback; close any conflicting listener or unfinished login and try again."
        )
    })?;

    let authorize = authorization_url(&pkce.challenge, &state);
    interaction.notify(LoginNotice::AuthUrl {
        url: authorize.clone(),
        instructions: Some("A browser window should open. Complete login to finish.".to_owned()),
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
    let code = match wait {
        CallbackWait::Callback(callback) => callback.code,
        CallbackWait::Manual(input) => parse_manual_callback(&input, &state)?,
    };
    exchange_code(TOKEN_URL, &code, &pkce.verifier, REDIRECT_URI, interaction).await
}

pub(super) fn parse_manual_callback(input: &str, expected_state: &str) -> Result<String> {
    let parsed = parse_authorization_input(input);
    let parsed_state = parsed
        .state
        .as_deref()
        .filter(|value| !value.is_empty())
        .context("Missing OAuth state")?;
    if expected_state.is_empty() || !constant_time_eq(parsed_state, expected_state) {
        bail!("OAuth state mismatch");
    }
    parsed
        .code
        .filter(|value| !value.is_empty())
        .context("Missing authorization code")
}

fn authorization_url(challenge: &str, state: &str) -> String {
    let mut url = Url::parse(AUTHORIZE_URL).expect("OpenAI Codex authorize URL is valid");
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", CLIENT_ID)
        .append_pair("redirect_uri", REDIRECT_URI)
        .append_pair("scope", SCOPE)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", state)
        .append_pair("id_token_add_organizations", "true")
        .append_pair("codex_cli_simplified_flow", "true")
        .append_pair("originator", "vanora");
    url.to_string()
}

async fn device_code_login(interaction: &LoginInteraction) -> Result<Value> {
    let client = http_client()?;
    let (status, payload) = post_json(
        &client,
        DEVICE_USER_CODE_URL,
        &json!({"client_id": CLIENT_ID}),
        &[],
        interaction.cancellation(),
    )
    .await?;
    if status == 404 {
        bail!(
            "OpenAI Codex device code login is not enabled for this server. Use browser login or verify the server URL."
        );
    }
    if !(200..300).contains(&status) {
        bail!(
            "OpenAI Codex device code request failed with status {status}. {}",
            super::support::oauth_error_detail(&payload)
        );
    }
    let device_auth_id = require_string(&payload, "device_auth_id")?;
    let user_code = require_string(&payload, "user_code")?;
    let interval = payload
        .get("interval")
        .and_then(|value| {
            value
                .as_f64()
                .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
        })
        .filter(|value: &f64| value.is_finite() && *value >= 0.0);
    interaction.notify(LoginNotice::DeviceCode {
        user_code: user_code.clone(),
        verification_uri: DEVICE_VERIFICATION_URI.to_owned(),
        expires_in_seconds: Some(DEVICE_LOGIN_TIMEOUT.as_secs()),
    });

    let code = poll_device(
        interaction,
        interval,
        Some(DEVICE_LOGIN_TIMEOUT.as_secs_f64()),
        false,
        "OpenAI Codex device login timed out",
        || async {
            let (status, payload) = post_json(
                &client,
                DEVICE_TOKEN_URL,
                &json!({
                    "device_auth_id": device_auth_id,
                    "user_code": user_code,
                }),
                &[],
                interaction.cancellation(),
            )
            .await?;
            if (200..300).contains(&status) {
                let authorization_code = payload
                    .get("authorization_code")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty());
                let code_verifier = payload
                    .get("code_verifier")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty());
                let (Some(authorization_code), Some(code_verifier)) =
                    (authorization_code, code_verifier)
                else {
                    return Ok(DevicePoll::Failed(
                        "Invalid OpenAI Codex device auth token response".to_owned(),
                    ));
                };
                return Ok(DevicePoll::Complete((
                    authorization_code.to_owned(),
                    code_verifier.to_owned(),
                )));
            }
            if status == 403 || status == 404 {
                return Ok(DevicePoll::Pending);
            }
            let error_code = payload
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    payload
                        .get("error")
                        .and_then(|error| error.get("code"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                });
            match error_code.as_deref() {
                Some("deviceauth_authorization_pending") => Ok(DevicePoll::Pending),
                Some("slow_down") => Ok(DevicePoll::SlowDown(None)),
                _ => Ok(DevicePoll::Failed(format!(
                    "OpenAI Codex device auth failed with status {status}. {}",
                    super::support::oauth_error_detail(&payload)
                ))),
            }
        },
    )
    .await?;
    exchange_code(
        TOKEN_URL,
        &code.0,
        &code.1,
        DEVICE_REDIRECT_URI,
        interaction,
    )
    .await
}

pub(super) async fn exchange_code(
    token_url: &str,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
    interaction: &LoginInteraction,
) -> Result<Value> {
    let client = http_client()?;
    let (status, payload) = post_form(
        &client,
        token_url,
        &[
            ("grant_type", "authorization_code".to_owned()),
            ("client_id", CLIENT_ID.to_owned()),
            ("code", code.to_owned()),
            ("code_verifier", verifier.to_owned()),
            ("redirect_uri", redirect_uri.to_owned()),
        ],
        &[],
        interaction.cancellation(),
    )
    .await?;
    if !(200..300).contains(&status) {
        bail!(
            "OpenAI Codex token exchange failed with status {status}. {}",
            super::support::oauth_error_detail(&payload)
        );
    }
    let access = require_string(&payload, "access_token")?;
    let refresh = require_string(&payload, "refresh_token")?;
    if payload.get("expires_in").and_then(Value::as_f64).is_none() {
        bail!("OpenAI Codex token exchange response has invalid expires_in");
    }
    let account_id = extract_account_id(&access)?;
    let mut credential = oauth_json(
        access,
        refresh,
        super::support::expiry_millis(
            payload
                .get("expires_in")
                .and_then(Value::as_f64)
                .expect("expires_in was checked above"),
            0,
        )?,
    );
    credential
        .as_object_mut()
        .expect("OAuth credential is an object")
        .insert("accountId".to_owned(), Value::String(account_id));
    Ok(credential)
}

pub(super) fn extract_account_id(access_token: &str) -> Result<String> {
    jwt_claim_string(access_token, JWT_CLAIM_PATH).context("Failed to extract accountId from token")
}
