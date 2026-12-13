//! OpenRouter's credential-aware model catalog endpoint.
//!
//! Pi starts from its checked-in catalog, then filters chat models using the
//! authenticated `GET /models/user` response. Non-chat entries keep their
//! catalog metadata because that endpoint only describes chat model access.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::{Client, Url, header::ACCEPT};
use serde_json::Value;

use crate::runtime::CancellationToken;

use super::{ModelCost, ModelCostTier, TypedProviderCatalog};

const OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";
const OPENROUTER_USER_MODELS_TIMEOUT: Duration = Duration::from_secs(15);

/// Filter and personalize an OpenRouter provider catalog using `/models/user`.
///
/// `credential` is the resolved API key or OAuth access token. `base_url` is
/// the provider's configured API base URL; regional OpenRouter URLs are
/// preserved. If no credential is available, or the endpoint returns 401,
/// 403, or 404, the original catalog is returned. Images, classifiers, and
/// their raw typed payloads are never filtered or personalized. Requests time
/// out after 15 seconds; cancellation, other non-success statuses, and invalid
/// response bodies return an error.
pub async fn personalize_openrouter_catalog(
    mut catalog: TypedProviderCatalog,
    credential: Option<&str>,
    base_url: Option<&str>,
    cancellation: Option<&CancellationToken>,
) -> Result<TypedProviderCatalog> {
    let Some(credential) = credential.filter(|credential| !credential.is_empty()) else {
        return Ok(catalog);
    };

    let endpoint = openrouter_user_models_endpoint(base_url)?;
    let client = Client::builder()
        .timeout(OPENROUTER_USER_MODELS_TIMEOUT)
        .build()
        .context("create OpenRouter model list HTTP client")?;
    let request = client
        .get(endpoint)
        .header(ACCEPT, "application/json")
        .bearer_auth(credential);

    let fetch = async move {
        let response = request
            .send()
            .await
            .context("request OpenRouter model list")?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED
            || status == reqwest::StatusCode::FORBIDDEN
            || status == reqwest::StatusCode::NOT_FOUND
        {
            return Ok(None);
        }
        if !status.is_success() {
            bail!("OpenRouter model list request failed: {}", status.as_u16());
        }
        let body = response
            .json::<Value>()
            .await
            .context("decode OpenRouter model list response")?;
        Ok(Some(body))
    };

    let body = if let Some(cancellation) = cancellation {
        if cancellation.is_cancelled() {
            bail!("OpenRouter model list request was aborted");
        }
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                bail!("OpenRouter model list request was aborted");
            }
            result = fetch => result?,
        }
    } else {
        fetch.await?
    };
    let Some(body) = body else {
        return Ok(catalog);
    };

    let entries = body
        .as_object()
        .and_then(|object| object.get("data"))
        .and_then(Value::as_array)
        .context("Invalid OpenRouter model list response")?;
    let mut allowed = HashMap::<String, &Value>::new();
    for entry in entries {
        if let Some(id) = entry.get("id").and_then(Value::as_str) {
            allowed.insert(id.to_owned(), entry);
        }
    }

    catalog.models = catalog
        .models
        .into_iter()
        .filter_map(|mut model| {
            let entry = allowed.get(&model.id)?;
            let top_provider = entry.get("top_provider");
            if let Some(context_window) = top_provider
                .and_then(|provider| provider.get("context_length"))
                .and_then(truthy_u64)
                .or_else(|| entry.get("context_length").and_then(truthy_u64))
            {
                model.context_window = context_window;
            }
            if let Some(max_tokens) = top_provider
                .and_then(|provider| provider.get("max_completion_tokens"))
                .and_then(truthy_u64)
            {
                model.max_output_tokens = max_tokens;
            }
            if let Some(pricing) = entry.get("pricing").filter(|pricing| is_truthy(pricing)) {
                model.cost = openrouter_cost(pricing);
            }
            Some(model)
        })
        .collect();

    Ok(catalog)
}

fn openrouter_user_models_endpoint(base_url: Option<&str>) -> Result<Url> {
    let base_url = base_url.unwrap_or(OPENROUTER_BASE_URL);
    let mut endpoint =
        Url::parse(base_url).with_context(|| format!("invalid OpenRouter base URL: {base_url}"))?;
    if !matches!(endpoint.scheme(), "http" | "https") {
        bail!("OpenRouter base URL must use http or https");
    }
    endpoint.set_query(None);
    endpoint.set_fragment(None);
    endpoint
        .path_segments_mut()
        .map_err(|_| anyhow::anyhow!("OpenRouter base URL cannot be a base"))?
        .pop_if_empty()
        .push("models")
        .push("user");
    Ok(endpoint)
}

fn truthy_u64(value: &Value) -> Option<u64> {
    let value = value.as_u64().or_else(|| {
        let value = value.as_f64()?;
        // Pi's `||` keeps any truthy numeric limit. ModelRecord stores limits
        // as integers, so also accept JSON numbers such as `4096.0` when the
        // value is exactly representable as a positive u64.
        if !value.is_finite() || value <= 0.0 || value.fract() != 0.0 || value >= u64::MAX as f64 {
            return None;
        }
        Some(value as u64)
    })?;
    (value != 0).then_some(value)
}

fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn openrouter_cost(pricing: &Value) -> ModelCost {
    let input = per_million(pricing.get("prompt"), 0.0);
    let output = per_million(pricing.get("completion"), 0.0);
    let cache_read = per_million(pricing.get("input_cache_read"), 0.0);
    let cache_write = per_million(pricing.get("input_cache_write"), 0.0);
    let base = ModelCost {
        input: Some(input),
        output: Some(output),
        cache_read: Some(cache_read),
        cache_write: Some(cache_write),
        tiers: Vec::new(),
    };

    let tiers = pricing
        .get("overrides")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|override_| {
            let object = override_.as_object()?;
            let input_tokens_above = object.get("min_prompt_tokens")?.as_u64()?;
            if object.contains_key("utc_start")
                || object.contains_key("utc_end")
                || object.contains_key("utc_days")
            {
                return None;
            }
            Some(ModelCostTier {
                input_tokens_above,
                input: Some(per_million(object.get("prompt"), input)),
                output: Some(per_million(object.get("completion"), output)),
                cache_read: Some(per_million(object.get("input_cache_read"), cache_read)),
                cache_write: Some(per_million(object.get("input_cache_write"), cache_write)),
            })
        })
        .collect::<Vec<_>>();

    ModelCost { tiers, ..base }
}

fn per_million(value: Option<&Value>, fallback: f64) -> f64 {
    let Some(per_token) = value.and_then(parse_float) else {
        return fallback;
    };
    if per_token < 0.0 || !per_token.is_finite() {
        return fallback;
    }
    let per_million = per_token * 1_000_000.0;
    format!("{per_million:.6}")
        .parse::<f64>()
        .unwrap_or(fallback)
}

fn parse_float(value: &Value) -> Option<f64> {
    match value {
        Value::String(value) => parse_float_prefix(value),
        Value::Number(value) => parse_float_prefix(&value.to_string()),
        _ => None,
    }
}

/// Match JavaScript's `Number.parseFloat` prefix behavior for OpenRouter's
/// decimal-string prices, including harmless whitespace and trailing text.
fn parse_float_prefix(value: &str) -> Option<f64> {
    let value = value.trim_start();
    let bytes = value.as_bytes();
    let mut index = match bytes.first().copied() {
        Some(b'+' | b'-') => 1,
        _ => 0,
    };
    let integer_start = index;
    while bytes.get(index).is_some_and(|byte| byte.is_ascii_digit()) {
        index += 1;
    }
    let mut has_digits = index > integer_start;
    if bytes.get(index).copied() == Some(b'.') {
        index += 1;
        let fraction_start = index;
        while bytes.get(index).is_some_and(|byte| byte.is_ascii_digit()) {
            index += 1;
        }
        has_digits |= index > fraction_start;
    }
    if !has_digits {
        return None;
    }

    let number_end = index;
    if matches!(bytes.get(index).copied(), Some(b'e' | b'E')) {
        let mut exponent_end = index + 1;
        if matches!(bytes.get(exponent_end).copied(), Some(b'+' | b'-')) {
            exponent_end += 1;
        }
        let exponent_start = exponent_end;
        while bytes
            .get(exponent_end)
            .is_some_and(|byte| byte.is_ascii_digit())
        {
            exponent_end += 1;
        }
        if exponent_end > exponent_start {
            index = exponent_end;
        } else {
            index = number_end;
        }
    }

    value[..index].parse().ok()
}
