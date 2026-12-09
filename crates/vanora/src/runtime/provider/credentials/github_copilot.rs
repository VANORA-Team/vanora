//! Refresh Pi's GitHub Copilot token and its account-enabled model list.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::{Client, Url};
use serde_json::Value;

use super::RefreshedToken;

const COPILOT_API_VERSION: &str = "2026-06-01";
const EXPIRY_SKEW_MS: u128 = 5 * 60 * 1000;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) fn resolve_auth_base_url(
    access_token: &str,
    credential: &serde_json::Map<String, Value>,
) -> String {
    get_base_url_from_token(access_token)
        .or_else(|| {
            credential
                .get("enterpriseUrl")
                .and_then(Value::as_str)
                .and_then(normalize_domain)
                .map(|domain| format!("https://copilot-api.{domain}"))
        })
        .unwrap_or_else(|| "https://api.individual.githubcopilot.com".to_owned())
}

pub(super) async fn request_refresh(
    refresh_token: &str,
    credential: &serde_json::Map<String, Value>,
) -> Result<RefreshedToken> {
    let enterprise_domain = credential
        .get("enterpriseUrl")
        .and_then(Value::as_str)
        .and_then(normalize_domain);
    let domain = enterprise_domain.as_deref().unwrap_or("github.com");
    let token_url = format!("https://api.{domain}/copilot_internal/v2/token");
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .build()
        .context("create HTTP client for Pi GitHub Copilot token refresh")?;
    let token_response = client
        .get(&token_url)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {refresh_token}"),
        )
        .header(reqwest::header::USER_AGENT, "GitHubCopilotChat/0.35.0")
        .header("Editor-Version", "vscode/1.107.0")
        .header("Editor-Plugin-Version", "copilot-chat/0.35.0")
        .header("Copilot-Integration-Id", "vscode-chat")
        .send()
        .await
        .context("request GitHub Copilot token refresh")?;
    let token_payload = read_json(token_response, "Copilot token refresh").await?;
    let access = require_string(&token_payload, "token")?;
    let expires_at = token_payload
        .get("expires_at")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .context("Invalid Copilot token response fields")?;
    let expires = ((expires_at * 1000.0) as u128)
        .saturating_sub(EXPIRY_SKEW_MS)
        .try_into()
        .context("GitHub Copilot OAuth refresh expiry is out of range")?;

    let base_url = get_base_url_from_token(&access)
        .or_else(|| {
            enterprise_domain
                .as_ref()
                .map(|domain| format!("https://copilot-api.{domain}"))
        })
        .unwrap_or_else(|| "https://api.individual.githubcopilot.com".to_owned());
    let models_url = format!("{base_url}/models");
    let models_response = client
        .get(&models_url)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {access}"))
        .header(reqwest::header::USER_AGENT, "GitHubCopilotChat/0.35.0")
        .header("Editor-Version", "vscode/1.107.0")
        .header("Editor-Plugin-Version", "copilot-chat/0.35.0")
        .header("Copilot-Integration-Id", "vscode-chat")
        .header("X-GitHub-Api-Version", COPILOT_API_VERSION)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .context("request Pi GitHub Copilot model catalog")?;
    let models_payload = read_json(models_response, "Copilot models").await?;
    let available_model_ids = parse_available_model_ids(
        &models_payload,
        base_url == "https://api.individual.githubcopilot.com",
    )?;

    let mut refreshed = RefreshedToken::new(access, refresh_token.to_owned(), expires);
    refreshed.fields.insert(
        "availableModelIds".to_owned(),
        Value::Array(available_model_ids.into_iter().map(Value::String).collect()),
    );
    if let Some(domain) = enterprise_domain {
        refreshed
            .fields
            .insert("enterpriseUrl".to_owned(), Value::String(domain));
    } else {
        refreshed.remove_fields.push("enterpriseUrl".to_owned());
    }
    Ok(refreshed)
}

async fn read_json(response: reqwest::Response, operation: &str) -> Result<Value> {
    let status = response.status();
    let reason = status.canonical_reason().unwrap_or(status.as_str());
    let body = response
        .text()
        .await
        .with_context(|| format!("read Pi GitHub Copilot {operation} response"))?;
    if !status.is_success() {
        bail!("{status} {reason}: {}", super::error_body_excerpt(&body));
    }
    serde_json::from_str(&body)
        .with_context(|| format!("parse Pi GitHub Copilot {operation} response"))
}

fn parse_available_model_ids(payload: &Value, allow_policy_fallback: bool) -> Result<Vec<String>> {
    let data = payload
        .get("data")
        .and_then(Value::as_array)
        .context("Invalid Copilot models response")?;
    let account_models = data
        .iter()
        .filter_map(|item| {
            let id = item.get("id")?.as_str()?;
            let supports_tool_calls = item
                .get("capabilities")
                .and_then(|capabilities| capabilities.get("supports"))
                .and_then(|supports| supports.get("tool_calls"))
                .and_then(Value::as_bool);
            if supports_tool_calls == Some(false) {
                return None;
            }
            Some((
                id.to_owned(),
                item.get("model_picker_enabled").and_then(Value::as_bool) == Some(true),
                item.get("policy")
                    .and_then(|policy| policy.get("state"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            ))
        })
        .collect::<Vec<_>>();
    let picker_model_ids = account_models
        .iter()
        .filter(|(_, picker_enabled, state)| {
            *picker_enabled && state.as_deref() != Some("disabled")
        })
        .map(|(id, _, _)| id.clone())
        .collect::<Vec<_>>();
    if !picker_model_ids.is_empty() || !allow_policy_fallback {
        return Ok(picker_model_ids);
    }
    Ok(account_models
        .into_iter()
        .filter(|(_, _, state)| state.as_deref() == Some("enabled"))
        .map(|(id, _, _)| id)
        .collect())
}

fn get_base_url_from_token(token: &str) -> Option<String> {
    let token_data = token.split("proxy-ep=").nth(1)?.split(';').next()?;
    if token_data.is_empty() {
        return None;
    }
    let api_host = if let Some(suffix) = token_data.strip_prefix("proxy.") {
        format!("api.{suffix}")
    } else {
        token_data.to_owned()
    };
    let url = Url::parse(&format!("https://{api_host}")).ok()?;
    url.host_str()?;
    Some(url.origin().ascii_serialization())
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

fn require_string(payload: &Value, field: &str) -> Result<String> {
    payload
        .get(field)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .with_context(|| format!("Invalid Copilot token response field {field}"))
}
