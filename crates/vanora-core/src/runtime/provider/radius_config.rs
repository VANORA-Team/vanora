//! Radius account-specific model catalogs fetched from the gateway config API.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use reqwest::{Client, Url};
use serde_json::{Value, json};

use crate::runtime::{
    classifier::ClassifierModel,
    images::{ImageModality, ImagesModel},
    model_catalog::{ModelCapabilities, ModelCost, ModelRecord},
};

const DEFAULT_GATEWAY: &str = "https://radius.pi.dev";
const GATEWAY_ENV: &str = "PI_RADIUS_GATEWAY";
const MAX_ERROR_BODY_CHARS: usize = 512;

/// The model endpoint and account-specific models returned by Radius `/v1/config`.
#[derive(Clone, Debug, PartialEq)]
pub struct RadiusGatewayConfig {
    pub base_url: String,
    pub models: Vec<RadiusGatewayModel>,
    pub images: Vec<ImagesModel>,
    pub classifiers: Vec<ClassifierModel>,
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

/// Convert account-specific Radius image models to provider-scoped records.
pub fn radius_gateway_image_models(
    provider_id: &str,
    config: &RadiusGatewayConfig,
) -> Vec<ImagesModel> {
    config
        .images
        .iter()
        .cloned()
        .map(|mut model| {
            model.provider = provider_id.to_owned();
            if model.base_url.is_empty() {
                model.base_url = config.base_url.clone();
            }
            model
        })
        .collect()
}

/// Convert account-specific Radius classifier models to provider-scoped records.
pub fn radius_gateway_classifier_models(
    provider_id: &str,
    config: &RadiusGatewayConfig,
) -> Vec<ClassifierModel> {
    config
        .classifiers
        .iter()
        .cloned()
        .map(|mut model| {
            model.provider = provider_id.to_owned();
            if model.base_url.is_empty() {
                model.base_url = config.base_url.clone();
            }
            model
        })
        .collect()
}

/// Serialize Radius models in Pi's `ModelsStore` entry shape.
pub fn radius_models_store_entry(models: &[ModelRecord], checked_at: u64) -> Value {
    radius_typed_models_store_entry(models, &[], &[], checked_at)
}

/// Serialize chat, image, and classifier Radius models in Pi's `ModelsStore` entry shape.
pub fn radius_typed_models_store_entry(
    models: &[ModelRecord],
    images: &[ImagesModel],
    classifiers: &[ClassifierModel],
    checked_at: u64,
) -> Value {
    let mut entries = models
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
    for image in images {
        if let Ok(mut entry) = serde_json::to_value(image) {
            if let Some(object) = entry.as_object_mut() {
                object.insert("type".to_owned(), json!("image"));
            }
            entries.push(entry);
        }
    }
    for classifier in classifiers {
        if let Ok(mut entry) = serde_json::to_value(classifier) {
            if let Some(object) = entry.as_object_mut() {
                object.insert("type".to_owned(), json!("classifier"));
            }
            entries.push(entry);
        }
    }
    json!({ "models": entries, "checkedAt": checked_at })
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
    let mut models = Vec::new();
    let mut images = Vec::new();
    let mut classifiers = Vec::new();
    for entry in entries {
        let model_type = entry.get("type").and_then(Value::as_str).unwrap_or("chat");
        match model_type {
            "chat" => {
                if let Some(model) = parse_radius_model(entry) {
                    models.push(model);
                }
            }
            "image" => {
                if let Some(image) = parse_radius_typed_model::<ImagesModel>(entry, &base_url, None)
                {
                    images.push(image);
                }
            }
            "classifier" => {
                if let Some(classifier) =
                    parse_radius_typed_model::<ClassifierModel>(entry, &base_url, None)
                {
                    classifiers.push(classifier);
                }
            }
            _ => {}
        }
    }
    // Some gateways still mix all types under `models`. Native sections take
    // precedence when a gateway returns both forms during a migration.
    for entry in value["images"].as_array().into_iter().flatten() {
        if let Some(image) =
            parse_radius_typed_model::<ImagesModel>(entry, &base_url, Some("pi-image"))
            && image.output.contains(&ImageModality::Image)
        {
            images.retain(|existing| existing.id != image.id);
            images.push(image);
        }
    }
    for entry in value["decision"].as_array().into_iter().flatten() {
        if let Some(classifier) =
            parse_radius_typed_model::<ClassifierModel>(entry, &base_url, Some("pi-decision"))
        {
            classifiers.retain(|existing| existing.id != classifier.id);
            classifiers.push(classifier);
        }
    }
    Ok(RadiusGatewayConfig {
        base_url,
        models,
        images,
        classifiers,
    })
}

fn parse_radius_typed_model<T: serde::de::DeserializeOwned>(
    value: &Value,
    default_base_url: &str,
    native_api: Option<&str>,
) -> Option<T> {
    let mut normalized = value.clone();
    let object = normalized.as_object_mut()?;
    if let Some(api) = native_api {
        // A native entry inherits the gateway's endpoint and cannot redirect its credential.
        object.insert("api".to_owned(), json!(api));
        object.insert("baseUrl".to_owned(), json!(default_base_url));
        for field in ["input", "output"] {
            if let Some(values) = object.get_mut(field).and_then(Value::as_array_mut) {
                values.retain(|value| matches!(value.as_str(), Some("text" | "image")));
            }
        }
    }
    object
        .entry("provider".to_owned())
        .or_insert_with(|| json!("radius"));
    if object
        .get("baseUrl")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        object.insert("baseUrl".to_owned(), json!(default_base_url));
    }
    serde_json::from_value(normalized).ok()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_chat_image_and_classifier_models_from_radius_config() {
        let config = parse_radius_gateway_config(json!({
            "baseUrl": "https://radius.example.test/v1",
            "models": [
                {
                    "type": "chat",
                    "id": "balanced",
                    "name": "Balanced",
                    "reasoning": true,
                    "input": ["text"],
                    "cost": {"input": 1.0, "output": 2.0, "cacheRead": 0.1, "cacheWrite": 0.2},
                    "contextWindow": 200000,
                    "maxTokens": 16384
                },
                {
                    "type": "image",
                    "id": "radius-img",
                    "name": "Radius Image",
                    "api": "openrouter-images",
                    "input": ["text"],
                    "output": ["image"],
                    "cost": {"input": 0.5, "output": 1.0, "cacheRead": 0.0, "cacheWrite": 0.0},
                    "contextWindow": 32768
                },
                {
                    "type": "classifier",
                    "id": "radius-cls",
                    "name": "Radius Classifier",
                    "api": "openai-decisions",
                    "input": ["text", "image"],
                    "cost": {"input": 0.1, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0},
                    "contextWindow": 65536
                }
            ],
            "images": [
                {
                    "id": "native-img", "name": "Draw", "baseUrl": "https://ignored.test",
                    "input": ["text", "video"], "output": ["image", "video"],
                    "cost": {"input": 1, "output": 2, "cacheRead": 0, "cacheWrite": 0}
                },
                {
                    "id": "text-only", "name": "Invalid", "input": ["text"], "output": ["text"],
                    "cost": {"input": 1, "output": 2, "cacheRead": 0, "cacheWrite": 0}
                }
            ],
            "decision": [
                {
                    "id": "native-cls", "name": "Filter", "input": ["text"], "contextWindow": 32768,
                    "cost": {"input": 0.2, "output": 0, "cacheRead": 0, "cacheWrite": 0}
                }
            ]
        }))
        .expect("typed radius config");

        assert_eq!(config.models.len(), 1);
        assert_eq!(config.images.len(), 2);
        assert_eq!(config.classifiers.len(), 2);
        let images = radius_gateway_image_models("radius", &config);
        assert_eq!(images[0].provider, "radius");
        assert_eq!(images[0].base_url, "https://radius.example.test/v1");
        let classifiers = radius_gateway_classifier_models("radius", &config);
        assert_eq!(classifiers[0].provider, "radius");
        assert_eq!(classifiers[0].base_url, "https://radius.example.test/v1");

        let chat = radius_gateway_models("radius", &config);
        let entry = radius_typed_models_store_entry(&chat, &images, &classifiers, 42);
        let cache =
            crate::runtime::model_catalog::parse_remote_model_catalog_cache("radius", entry)
                .expect("cache");
        assert_eq!(cache.models.len(), 1);
        assert_eq!(cache.images.len(), 2);
        assert_eq!(cache.classifiers.len(), 2);
        let image = cache.images.iter().find(|m| m.id == "native-img").unwrap();
        assert_eq!(image.api, "pi-image");
        assert_eq!(image.base_url, "https://radius.example.test/v1");
        let classifier = cache
            .classifiers
            .iter()
            .find(|m| m.id == "native-cls")
            .unwrap();
        assert_eq!(classifier.api.as_str(), "pi-decision");
    }
}
