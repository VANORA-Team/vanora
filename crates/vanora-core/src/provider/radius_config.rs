//! Radius account-specific model catalogs fetched from the gateway config API.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use reqwest::{Client, Url};
use serde_json::{Value, json};

use crate::model_catalog::{ModelCapabilities, ModelCost, ModelRecord};

const DEFAULT_GATEWAY: &str = "https://radius.pi.dev";
const GATEWAY_ENV: &str = "PI_RADIUS_GATEWAY";
const MAX_ERROR_BODY_CHARS: usize = 512;

/// The model endpoint and account-specific models returned by Radius `/v1/config`.
#[derive(Clone, Debug, PartialEq)]
pub struct RadiusGatewayConfig {
    pub base_url: String,
    pub models: Vec<RadiusGatewayModel>,
}

/// A model exposed by a Radius gateway account.
#[derive(Clone, Debug, PartialEq)]
pub struct RadiusGatewayModel {
    pub id: String,
    pub name: String,
    pub reasoning: bool,
    pub thinking_level_map: Option<BTreeMap<String, Option<String>>>,
    pub input: Vec<String>,
    pub cost: ModelCost,
    pub context_window: u64,
    pub max_tokens: u64,
}

/// Fetch and validate a Radius gateway's account-specific model configuration.
///
/// The gateway follows Pi's `gateway` option, `PI_RADIUS_GATEWAY`, then the
/// built-in Radius URL. The `/v1/config` path is rooted at the gateway host,
/// matching Pi's `new URL("/v1/config", gateway)` behavior.
pub async fn fetch_radius_gateway_config(
    gateway: Option<&str>,
    api_key: Option<&str>,
) -> Result<RadiusGatewayConfig> {
    let gateway = gateway
        .filter(|gateway| !gateway.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| std::env::var(GATEWAY_ENV).ok())
        .unwrap_or_else(|| DEFAULT_GATEWAY.to_owned());
    let gateway = normalize_gateway(&gateway)?;
    let config_url = gateway
        .join("/v1/config")
        .context("construct Radius gateway config URL")?;
    // Pi passes the model-refresh abort signal to fetch and leaves timeout
    // policy to the caller; do not add a second fixed deadline here.
    let client = Client::builder()
        .build()
        .context("create Radius gateway config HTTP client")?;
    let mut request = client
        .get(config_url.clone())
        .header(reqwest::header::ACCEPT, "application/json");
    if let Some(api_key) = api_key.filter(|api_key| !api_key.is_empty()) {
        request = request.bearer_auth(api_key);
    }
    let response = request
        .send()
        .await
        .with_context(|| format!("request Radius gateway config from {gateway}"))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .context("read Radius gateway config response")?;
    if !status.is_success() {
        let detail = truncate_error_body(&body);
        bail!(
            "Could not load Radius config from {gateway}: {}: {detail}",
            status.as_u16()
        );
    }
    let value: Value = serde_json::from_str(&body).context("parse Radius gateway config JSON")?;
    parse_radius_gateway_config(value)
        .with_context(|| format!("Invalid Radius config from {gateway}"))
}

/// Convert account-specific Radius models to Pi-compatible provider records.
pub fn radius_gateway_models(provider_id: &str, config: &RadiusGatewayConfig) -> Vec<ModelRecord> {
    config
        .models
        .iter()
        .map(|model| ModelRecord {
            provider: provider_id.to_owned(),
            id: model.id.clone(),
            name: model.name.clone(),
            api: "pi-messages".to_owned(),
            base_url: Some(config.base_url.clone()),
            context_window: model.context_window,
            max_output_tokens: model.max_tokens,
            capabilities: ModelCapabilities {
                input_modalities: model.input.clone(),
                output_modalities: vec!["text".to_owned()],
                reasoning: model.reasoning,
                tools: None,
                structured_output: None,
            },
            cost: model.cost.clone(),
            thinking_level_map: model.thinking_level_map.clone(),
            prompt_cache: None,
            input_limits: None,
            headers: BTreeMap::new(),
            compat: None,
            extra: BTreeMap::new(),
        })
        .collect()
}

/// Serialize Radius models in Pi's `ModelsStore` entry shape.
pub fn radius_models_store_entry(models: &[ModelRecord], checked_at: u64) -> Value {
    let models = models
        .iter()
        .map(|model| {
            let mut entry = json!({
                "type": "chat",
                "id": model.id,
                "name": model.name,
                "api": model.api,
                "provider": model.provider,
                "baseUrl": model.base_url,
                "reasoning": model.capabilities.reasoning,
                "input": model.capabilities.input_modalities,
                "cost": model.cost,
                "contextWindow": model.context_window,
                "maxTokens": model.max_output_tokens,
            });
            if let Some(thinking_level_map) = &model.thinking_level_map {
                entry["thinkingLevelMap"] = json!(thinking_level_map);
            }
            entry
        })
        .collect::<Vec<_>>();
    json!({ "models": models, "checkedAt": checked_at })
}

pub(crate) fn parse_radius_gateway_config(value: Value) -> Result<RadiusGatewayConfig> {
    let object = value
        .as_object()
        .context("Radius config must be a JSON object")?;
    let base_url = object
        .get("baseUrl")
        .and_then(Value::as_str)
        .context("Radius config has no string baseUrl")?
        .to_owned();
    let entries = object
        .get("models")
        .and_then(Value::as_array)
        .context("Radius config has no models array")?;
    let models = entries.iter().filter_map(parse_radius_model).collect();
    Ok(RadiusGatewayConfig { base_url, models })
}

fn parse_radius_model(value: &Value) -> Option<RadiusGatewayModel> {
    let object = value.as_object()?;
    let id = object.get("id")?.as_str()?.to_owned();
    let name = object.get("name")?.as_str()?.to_owned();
    let reasoning = object.get("reasoning")?.as_bool()?;
    let input = object
        .get("input")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let cost_value = object.get("cost")?;
    if !cost_value.is_object() {
        return None;
    }
    let cost = serde_json::from_value::<ModelCost>(cost_value.clone()).ok()?;
    let context_window = object.get("contextWindow")?.as_u64()?;
    let max_tokens = object.get("maxTokens")?.as_u64()?;
    let thinking_level_map = object
        .get("thinkingLevelMap")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok());

    Some(RadiusGatewayModel {
        id,
        name,
        reasoning,
        thinking_level_map,
        input,
        cost,
        context_window,
        max_tokens,
    })
}

fn normalize_gateway(value: &str) -> Result<Url> {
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

fn truncate_error_body(body: &str) -> String {
    let body = body.trim();
    let mut truncated = String::new();
    let mut utf16_units = 0;
    for character in body.chars() {
        let character_units = character.len_utf16();
        if utf16_units + character_units > MAX_ERROR_BODY_CHARS {
            truncated.push('…');
            return truncated;
        }
        utf16_units += character_units;
        truncated.push(character);
    }
    truncated
}
