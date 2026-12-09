//! GitHub Copilot device-code login, Copilot token exchange, and model policy setup.

use anyhow::{Context, Result, bail};
use reqwest::Url;
use serde_json::Value;

use super::support::{
    DevicePoll, http_client, poll_device, post_form, require_string, require_trusted_http_url,
    trusted_http_url,
};
use super::{LoginInteraction, LoginNotice, LoginOptions, LoginPrompt, oauth_json};

const CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";
const COPILOT_API_VERSION: &str = "2026-06-01";
const EXPIRY_SKEW_MS: u128 = 5 * 60 * 1000;
const USER_AGENT: &str = "GitHubCopilotChat/0.35.0";

pub(super) async fn login(
    interaction: &LoginInteraction,
    _options: &LoginOptions,
) -> Result<Value> {
    let input = interaction
        .prompt(LoginPrompt::text_with_placeholder(
            "GitHub Enterprise URL/domain (blank for github.com)",
            "company.ghe.com",
        ))
        .await?;
    let enterprise_domain = normalize_domain(&input);
    if !input.trim().is_empty() && enterprise_domain.is_none() {
        bail!("Invalid GitHub Enterprise URL/domain");
    }
    let domain = enterprise_domain.as_deref().unwrap_or("github.com");

    let device = start_device_flow(domain, interaction).await?;
    interaction.notify(LoginNotice::DeviceCode {
        user_code: device.user_code.clone(),
        verification_uri: device.verification_uri.clone(),
        expires_in_seconds: Some(device.expires_in),
    });
    let github_token = poll_for_access_token(domain, &device, interaction).await?;
    let (access, expires) = fetch_copilot_token(domain, &github_token, interaction).await?;
    let base_url = copilot_base_url(&access, enterprise_domain.as_deref());
    let (available, policy) = fetch_models(&base_url, domain, &access, interaction).await?;
    let mut enabled = Vec::new();
    if !policy.is_empty() {
        interaction.notify(LoginNotice::progress("Enabling models..."));
        enabled = enable_models(&base_url, &access, &policy, interaction).await;
    }
    let mut available_model_ids = available;
    for model_id in enabled {
        if !available_model_ids.contains(&model_id) {
            available_model_ids.push(model_id);
        }
    }

    let mut credential = oauth_json(access, github_token, expires);
    let object = credential
        .as_object_mut()
        .expect("OAuth credential is an object");
    object.insert(
        "availableModelIds".to_owned(),
        Value::Array(available_model_ids.into_iter().map(Value::String).collect()),
    );
    if let Some(domain) = enterprise_domain {
        object.insert("enterpriseUrl".to_owned(), Value::String(domain));
    }
    Ok(credential)
}

fn normalize_domain(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("https://{trimmed}")
    };
    Url::parse(&candidate).ok()?.host_str().map(str::to_owned)
}

struct DeviceCode {
    device_code: String,
    user_code: String,
    verification_uri: String,
    interval: Option<f64>,
    expires_in: u64,
}

async fn start_device_flow(domain: &str, interaction: &LoginInteraction) -> Result<DeviceCode> {
    let client = http_client()?;
    let (status, payload) = post_form(
        &client,
        &format!("https://{domain}/login/device/code"),
        &[
            ("client_id", CLIENT_ID.to_owned()),
            ("scope", "read:user".to_owned()),
        ],
        &[
            ("accept", "application/json".to_owned()),
            ("user-agent", USER_AGENT.to_owned()),
        ],
        interaction.cancellation(),
    )
    .await?;
    if !(200..300).contains(&status) {
        bail!(
            "GitHub device code request failed with status {status}. {}",
            super::support::oauth_error_detail(&payload)
        );
    }
    let device_code = require_string(&payload, "device_code")?;
    let user_code = require_string(&payload, "user_code")?;
    let verification_uri = require_trusted_http_url(&payload, "verification_uri")?;
    let interval = payload.get("interval").and_then(Value::as_f64);
    let expires_in = payload
        .get("expires_in")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
        .context("GitHub device code response has invalid expires_in")?;
    Ok(DeviceCode {
        device_code,
        user_code,
        verification_uri,
        interval,
        expires_in: expires_in.round() as u64,
    })
}

async fn poll_for_access_token(
    domain: &str,
    device: &DeviceCode,
    interaction: &LoginInteraction,
) -> Result<String> {
    let client = http_client()?;
    poll_device(
        interaction,
        device.interval,
        Some(device.expires_in as f64),
        true,
        "GitHub device login timed out",
        || async {
            let (status, payload) = post_form(
                &client,
                &format!("https://{domain}/login/oauth/access_token"),
                &[
                    ("client_id", CLIENT_ID.to_owned()),
                    ("device_code", device.device_code.clone()),
                    (
                        "grant_type",
                        "urn:ietf:params:oauth:grant-type:device_code".to_owned(),
                    ),
                ],
                &[
                    ("accept", "application/json".to_owned()),
                    ("user-agent", USER_AGENT.to_owned()),
                ],
                interaction.cancellation(),
            )
            .await?;
            if !(200..300).contains(&status) {
                return Ok(DevicePoll::Failed(format!(
                    "GitHub device token request failed with status {status}"
                )));
            }
            if let Some(access) = payload
                .get("access_token")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
            {
                return Ok(DevicePoll::Complete(access.to_owned()));
            }
            match payload.get("error").and_then(Value::as_str) {
                Some("authorization_pending") => Ok(DevicePoll::Pending),
                Some("slow_down") => Ok(DevicePoll::SlowDown(
                    payload.get("interval").and_then(Value::as_f64),
                )),
                Some(error) => {
                    let description = payload
                        .get("error_description")
                        .and_then(Value::as_str)
                        .map(|value| format!(": {value}"))
                        .unwrap_or_default();
                    Ok(DevicePoll::Failed(format!(
                        "GitHub device flow failed: {error}{description}"
                    )))
                }
                None => Ok(DevicePoll::Failed(
                    "Invalid GitHub device token response".to_owned(),
                )),
            }
        },
    )
    .await
}

fn copilot_headers() -> Vec<(&'static str, String)> {
    vec![
        ("accept", "application/json".to_owned()),
        ("user-agent", USER_AGENT.to_owned()),
        ("editor-version", "vscode/1.107.0".to_owned()),
        ("editor-plugin-version", "copilot-chat/0.35.0".to_owned()),
        ("copilot-integration-id", "vscode-chat".to_owned()),
    ]
}

async fn fetch_copilot_token(
    domain: &str,
    github_token: &str,
    interaction: &LoginInteraction,
) -> Result<(String, u64)> {
    let client = http_client()?;
    let mut headers = copilot_headers();
    headers.push(("authorization", format!("Bearer {github_token}")));
    let (status, payload) = super::support::get_json(
        &client,
        &format!("https://api.{domain}/copilot_internal/v2/token"),
        &headers,
        interaction.cancellation(),
    )
    .await?;
    if !(200..300).contains(&status) {
        bail!(
            "GitHub Copilot token request failed with status {status}. {}",
            super::support::oauth_error_detail(&payload)
        );
    }
    let access = require_string(&payload, "token")?;
    let expires_at = payload
        .get("expires_at")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .context("Invalid Copilot token response fields")?;
    let expires = ((expires_at * 1000.0).round() as u128)
        .saturating_sub(EXPIRY_SKEW_MS)
        .try_into()
        .context("GitHub Copilot OAuth expiry is out of range")?;
    Ok((access, expires))
}

pub(super) fn copilot_base_url(access_token: &str, enterprise_domain: Option<&str>) -> String {
    access_token
        .split("proxy-ep=")
        .nth(1)
        .and_then(|value| value.split(';').next())
        .filter(|value| !value.is_empty())
        .map(|value| {
            if let Some(suffix) = value.strip_prefix("proxy.") {
                format!("https://api.{suffix}")
            } else {
                format!("https://{value}")
            }
        })
        .filter(|url| trusted_http_url(Some(url)).is_some())
        .or_else(|| enterprise_domain.map(|domain| format!("https://copilot-api.{domain}")))
        .unwrap_or_else(|| "https://api.individual.githubcopilot.com".to_owned())
}

async fn fetch_models(
    base_url: &str,
    domain: &str,
    access_token: &str,
    interaction: &LoginInteraction,
) -> Result<(Vec<String>, Vec<String>)> {
    let client = http_client()?;
    let mut headers = copilot_headers();
    headers.push(("authorization", format!("Bearer {access_token}")));
    headers.push(("x-github-api-version", COPILOT_API_VERSION.to_owned()));
    let (status, payload) = super::support::get_json(
        &client,
        &format!("{base_url}/models"),
        &headers,
        interaction.cancellation(),
    )
    .await?;
    if !(200..300).contains(&status) {
        bail!(
            "GitHub Copilot model catalog request failed with status {status}. {}",
            super::support::oauth_error_detail(&payload)
        );
    }
    let data = payload
        .get("data")
        .and_then(Value::as_array)
        .context("Invalid Copilot models response")?;
    let allow_policy_fallback = base_url == "https://api.individual.githubcopilot.com";
    let account_models = data
        .iter()
        .filter_map(|item| {
            let id = item.get("id")?.as_str()?.to_owned();
            let supports_tool_calls = item
                .get("capabilities")
                .and_then(|capabilities| capabilities.get("supports"))
                .and_then(|supports| supports.get("tool_calls"))
                .and_then(Value::as_bool);
            if supports_tool_calls == Some(false) {
                return None;
            }
            Some((
                id,
                item.get("model_picker_enabled").and_then(Value::as_bool) == Some(true),
                item.get("policy")
                    .and_then(|policy| policy.get("state"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            ))
        })
        .collect::<Vec<_>>();
    let picker_ids = account_models
        .iter()
        .filter(|(_, picker_enabled, state)| {
            *picker_enabled && state.as_deref() != Some("disabled")
        })
        .map(|(id, _, _)| id.clone())
        .collect::<Vec<_>>();
    let use_policy_fallback = allow_policy_fallback && picker_ids.is_empty();
    let available = if picker_ids.is_empty() && allow_policy_fallback {
        account_models
            .iter()
            .filter(|(_, _, state)| state.as_deref() == Some("enabled"))
            .map(|(id, _, _)| id.clone())
            .collect()
    } else {
        picker_ids
    };
    let policy = account_models
        .iter()
        .filter(|(id, picker_enabled, state)| {
            state.as_deref() == Some("unconfigured")
                && (*picker_enabled || use_policy_fallback)
                && crate::runtime::model_catalog::static_models()
                    .iter()
                    .any(|model| model.provider == domain_provider_id(domain) && model.id == *id)
        })
        .map(|(id, _, _)| id.clone())
        .collect();
    Ok((available, policy))
}

/// Copilot's model catalog lives under the `github-copilot` provider for both
/// github.com and enterprise domains.
fn domain_provider_id(_domain: &str) -> &'static str {
    "github-copilot"
}

async fn enable_models(
    base_url: &str,
    access_token: &str,
    model_ids: &[String],
    interaction: &LoginInteraction,
) -> Vec<String> {
    let client = match http_client() {
        Ok(client) => client,
        Err(_) => return Vec::new(),
    };
    let mut enabled = Vec::new();
    for model_id in model_ids {
        let mut headers = copilot_headers();
        headers.push(("authorization", format!("Bearer {access_token}")));
        headers.push(("openai-intent", "chat-policy".to_owned()));
        headers.push(("x-interaction-type", "chat-policy".to_owned()));
        let (status, _) = match post_form(
            &client,
            &format!("{base_url}/models/{model_id}/policy"),
            &[("state", "enabled".to_owned())],
            &headers,
            interaction.cancellation(),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => break,
        };
        if (200..300).contains(&status) {
            enabled.push(model_id.clone());
        } else if status == 429 {
            break;
        }
    }
    enabled
}
