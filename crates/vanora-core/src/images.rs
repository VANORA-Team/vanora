//! OpenRouter's non-streaming image generation API over Chat Completions.
//!
//! This module is intentionally self-contained until image APIs are wired into
//! the provider registry. Its public types describe only the inputs and output
//! needed by image generation.

use std::{collections::BTreeMap, time::Duration};

use reqwest::{
    Client,
    header::{ACCEPT, HeaderMap, HeaderName, HeaderValue},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const OPENROUTER_IMAGES_API: &str = "openrouter-images";
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(600);

/// An output modality supported by an image model.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageModality {
    Text,
    Image,
}

/// An input modality accepted by an image model.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ImagesInputModality {
    Text,
    Image,
}

/// Per-million-token prices used to estimate request cost.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageModelCost {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiers: Vec<ImagesCostTier>,
}

/// Cost rates selected when a request exceeds an input-token threshold.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImagesCostTier {
    pub input_tokens_above: u64,
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

/// Model metadata required by the OpenRouter Images API.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImagesModel {
    pub provider: String,
    pub api: String,
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub input: Vec<ImagesInputModality>,
    /// The modalities listed by the model catalog. Image generation always
    /// requests images; text is requested when this list contains `Text`.
    pub output: Vec<ImageModality>,
    pub cost: ImageModelCost,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
}

/// Text or base64-encoded image content sent as the user message.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ImagesInputContent {
    Text {
        text: String,
    },
    Image {
        #[serde(rename = "mimeType")]
        mime_type: String,
        data: String,
    },
}

/// A single image-generation request's input content.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImagesContext {
    pub input: Vec<ImagesInputContent>,
}

/// Per-request authentication and transport options.
#[derive(Clone, Debug, Default)]
pub struct ImagesOptions {
    pub api_key: Option<String>,
    /// Additional headers override model-level headers with the same name.
    pub headers: BTreeMap<String, String>,
    pub timeout: Option<Duration>,
}

/// Generated text or image output.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ImagesOutputContent {
    Text {
        text: String,
    },
    Image {
        #[serde(rename = "mimeType")]
        mime_type: String,
        data: String,
    },
}

/// Stop condition for an image-generation request.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ImagesStopReason {
    Stop,
    Error,
    Aborted,
}

/// Token counts and catalog-derived cost for a completed request.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImagesUsage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub total_tokens: u64,
    pub cost: ImagesCost,
}

/// Estimated cost components, in USD.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImagesCost {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub total: f64,
    #[serde(default)]
    pub total_from_provider: bool,
}

/// Structured response returned for both successful and failed requests.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantImages {
    pub api: String,
    pub provider: String,
    pub model: String,
    pub output: Vec<ImagesOutputContent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ImagesUsage>,
    pub stop_reason: ImagesStopReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// Unix timestamp in milliseconds.
    pub timestamp: u64,
}

impl AssistantImages {
    fn new(model: &ImagesModel) -> Self {
        Self {
            api: model.api.clone(),
            provider: model.provider.clone(),
            model: model.id.clone(),
            output: Vec::new(),
            response_id: None,
            usage: None,
            stop_reason: ImagesStopReason::Stop,
            error_message: None,
            timestamp: timestamp_millis(),
        }
    }

    fn fail(&mut self, message: impl Into<String>) {
        self.stop_reason = ImagesStopReason::Error;
        self.error_message = Some(message.into());
    }
}

/// Generate images through OpenRouter's Chat Completions endpoint.
///
/// The response always uses `AssistantImages`, including authentication,
/// transport, HTTP, and response-decoding failures.
pub async fn generate_images(
    model: &ImagesModel,
    context: &ImagesContext,
    options: &ImagesOptions,
) -> AssistantImages {
    let mut result = AssistantImages::new(model);

    if model.api != OPENROUTER_IMAGES_API {
        result.fail(format!(
            "OpenRouter Images API requires api={OPENROUTER_IMAGES_API:?}"
        ));
        return result;
    }

    let Some(api_key) = options.api_key.as_deref().filter(|key| !key.is_empty()) else {
        result.fail(format!("No API key for provider: {}", model.provider));
        return result;
    };

    let headers = match request_headers(model, options) {
        Ok(headers) => headers,
        Err(error) => {
            result.fail(error);
            return result;
        }
    };
    let mut client_builder = Client::builder();
    client_builder = client_builder.timeout(options.timeout.unwrap_or(DEFAULT_REQUEST_TIMEOUT));
    let client = match client_builder.build() {
        Ok(client) => client,
        Err(error) => {
            result.fail(format!("create OpenRouter HTTP client: {error}"));
            return result;
        }
    };

    let content = context
        .input
        .iter()
        .map(|item| match item {
            ImagesInputContent::Text { text } => json!({"type": "text", "text": text}),
            ImagesInputContent::Image { mime_type, data } => json!({
                "type": "image_url",
                "image_url": { "url": format!("data:{mime_type};base64,{data}") }
            }),
        })
        .collect::<Vec<_>>();
    let modalities = if model.output.contains(&ImageModality::Text) {
        json!(["image", "text"])
    } else {
        json!(["image"])
    };
    let body = json!({
        "model": model.id,
        "messages": [{ "role": "user", "content": content }],
        "stream": false,
        "modalities": modalities,
    });
    let endpoint = format!("{}/chat/completions", model.base_url.trim_end_matches('/'));
    let response = match client
        .post(endpoint)
        .bearer_auth(api_key)
        .header(ACCEPT, "application/json")
        .headers(headers)
        .json(&body)
        .send()
        .await
    {
        Ok(response) => response,
        Err(error) => {
            result.fail(format!("send OpenRouter Images request: {error}"));
            return result;
        }
    };

    let status = response.status();
    let response_body = match response.text().await {
        Ok(body) => body,
        Err(error) => {
            result.fail(format!("read OpenRouter Images response: {error}"));
            return result;
        }
    };
    if !status.is_success() {
        result.fail(format_http_error(status, &response_body));
        return result;
    }

    let response: Value = match serde_json::from_str(&response_body) {
        Ok(response) => response,
        Err(error) => {
            result.fail(format!("parse OpenRouter Images response: {error}"));
            return result;
        }
    };
    if let Some(error) = response.get("error").filter(|error| !error.is_null()) {
        result.fail(format!(
            "OpenRouter Images error: {}",
            format_api_error(error)
        ));
        return result;
    }

    result.response_id = response
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(usage) = response.get("usage") {
        result.usage = Some(parse_usage(usage, &model.cost));
    }

    if let Some(choice) = response
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
    {
        let message = choice.get("message").unwrap_or(&Value::Null);
        if let Some(text) = message.get("content").and_then(Value::as_str)
            && !text.is_empty()
        {
            result
                .output
                .push(ImagesOutputContent::Text { text: text.into() });
        }
        if let Some(images) = message.get("images").and_then(Value::as_array) {
            for image in images {
                let image_url = image
                    .get("image_url")
                    .and_then(|value| value.as_str().or_else(|| value.get("url")?.as_str()));
                if let Some(image_url) = image_url
                    && let Some((mime_type, data)) = parse_base64_data_url(image_url)
                {
                    result.output.push(ImagesOutputContent::Image {
                        mime_type: mime_type.to_owned(),
                        data: data.to_owned(),
                    });
                }
            }
        }
    }

    result
}

fn request_headers(model: &ImagesModel, options: &ImagesOptions) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
    for (name, value) in model.headers.iter().chain(options.headers.iter()) {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|error| format!("invalid provider header name: {error}"))?;
        let value = value
            .parse::<HeaderValue>()
            .map_err(|error| format!("invalid provider header value: {error}"))?;
        headers.insert(name, value);
    }
    Ok(headers)
}

fn parse_base64_data_url(url: &str) -> Option<(&str, &str)> {
    let value = url.strip_prefix("data:")?;
    let (metadata, data) = value.split_once(',')?;
    let (mime_type, encoding) = metadata.split_once(';')?;
    if mime_type.is_empty() || encoding != "base64" || data.is_empty() {
        return None;
    }
    Some((mime_type, data))
}

fn parse_usage(raw: &Value, cost: &ImageModelCost) -> ImagesUsage {
    let prompt_tokens = raw
        .get("prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached_tokens = raw
        .pointer("/prompt_tokens_details/cached_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_write_tokens = raw
        .pointer("/prompt_tokens_details/cache_write_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_read_tokens = if cache_write_tokens > 0 {
        cached_tokens.saturating_sub(cache_write_tokens)
    } else {
        cached_tokens
    };
    let input = prompt_tokens.saturating_sub(cache_read_tokens.saturating_add(cache_write_tokens));
    let output = raw
        .get("completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cost_input = token_cost(input, cost.input);
    let cost_output = token_cost(output, cost.output);
    let cost_cache_read = token_cost(cache_read_tokens, cost.cache_read);
    let cost_cache_write = token_cost(cache_write_tokens, cost.cache_write);

    ImagesUsage {
        input,
        output,
        cache_read: cache_read_tokens,
        cache_write: cache_write_tokens,
        total_tokens: input
            .saturating_add(output)
            .saturating_add(cache_read_tokens)
            .saturating_add(cache_write_tokens),
        cost: ImagesCost {
            input: cost_input,
            output: cost_output,
            cache_read: cost_cache_read,
            cache_write: cost_cache_write,
            total: cost_input + cost_output + cost_cache_read + cost_cache_write,
            total_from_provider: false,
        },
    }
}

fn token_cost(tokens: u64, dollars_per_million: f64) -> f64 {
    dollars_per_million * tokens as f64 / 1_000_000.0
}

fn format_api_error(error: &Value) -> String {
    let code = error.get("code").and_then(Value::as_str);
    let message = error.get("message").and_then(Value::as_str);
    match (code, message) {
        (Some(code), Some(message)) => format!("{code}: {message}"),
        (Some(code), None) => code.to_owned(),
        (None, Some(message)) => message.to_owned(),
        (None, None) => error.to_string(),
    }
}

fn format_http_error(status: reqwest::StatusCode, body: &str) -> String {
    let parsed = serde_json::from_str::<Value>(body).ok();
    let error = parsed
        .as_ref()
        .and_then(|value| value.get("error"))
        .and_then(Value::as_object);
    let message = error
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if body.trim().is_empty() {
                "no response body".to_owned()
            } else {
                truncate_error_body(body)
            }
        });
    let code_suffix = error
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
        .map(|code| format!(" ({code})"))
        .unwrap_or_default();
    format!("OpenRouter returned HTTP {status}: {message}{code_suffix}")
}

fn truncate_error_body(body: &str) -> String {
    const MAX_ERROR_BODY_CHARS: usize = 4000;
    match body.char_indices().nth(MAX_ERROR_BODY_CHARS) {
        Some((end, _)) => format!(
            "{}... [truncated {} chars]",
            &body[..end],
            body[end..].chars().count()
        ),
        None => body.to_owned(),
    }
}

fn timestamp_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or_default()
}
