//! Non-streaming image generation for OpenRouter, Radius and OpenAI-compatible gateways.

use std::{
    collections::BTreeMap,
    env,
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use reqwest::{
    Client,
    header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::sleep;

use crate::runtime::{CancellationToken, ProviderEnv, classifier::ClassifierClientIdentity};

pub(super) const OPENAI_IMAGES_API: &str = "openai-images";
pub(super) const OPENROUTER_IMAGES_API: &str = "openrouter-images";
pub(super) const OPENROUTER_CHAT_IMAGES_API: &str = "openrouter-chat-images";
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
    /// Image tokens can have a different rate than text from the same model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_output: Option<f64>,
    /// Some models also advertise a fixed price by resolution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_image: Option<Value>,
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

/// Model metadata for the selected image generation API.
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
#[derive(Clone, Default)]
pub struct ImagesOptions {
    pub api_key: Option<String>,
    /// Provider-scoped environment overrides used while resolving credentials.
    /// Non-empty values take precedence over ambient process variables.
    pub env: Option<ProviderEnv>,
    /// User-Agent and provider attribution headers for this request.
    pub identity: Option<ImagesClientIdentity>,
    /// Optional HTTP client used as the transport for this request.
    ///
    /// This is the Rust equivalent of Pi's custom `fetch` option. Request
    /// headers, timeout, and cancellation are still applied by this adapter.
    pub http_client: Option<Client>,
    /// Additional headers override model-level headers; `None` removes a model header.
    pub headers: BTreeMap<String, Option<String>>,
    pub timeout: Option<Duration>,
    /// Retry count for transport and HTTP errors. OpenRouter defaults to zero and Radius to two.
    pub max_retries: Option<u32>,
    /// Maximum provider-requested retry delay. Defaults to 60 seconds; zero disables the limit.
    pub max_retry_delay: Option<Duration>,
    /// Optional target aspect ratio, such as `16:9`.
    pub aspect_ratio: Option<String>,
    /// Optional target resolution, such as `2K`.
    pub size: Option<String>,
    /// Optional image quality for the OpenAI Images endpoint.
    pub quality: Option<String>,
    /// Optional session identifier for Radius requests.
    pub session_id: Option<String>,
    /// Additional request metadata accepted by the Radius gateway.
    pub metadata: Option<BTreeMap<String, Value>>,
    /// Cancels an active request or retry delay.
    pub cancellation: Option<CancellationToken>,
    /// Request payload hook, called after the default body is built.
    pub on_payload: Option<ImagesPayloadHook>,
    /// Response hook, called after a successful HTTP response body is decoded.
    pub on_response: Option<ImagesResponseHook>,
}

/// Client identity accepted by image requests. This shares the same identity
/// shape and formatting rules as classifier requests.
pub type ImagesClientIdentity = ClassifierClientIdentity;

/// Future returned by an image request payload hook.
pub type ImagesPayloadHookFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Option<Value>, String>> + Send + 'a>>;

/// Async equivalent of Pi's image `onPayload` hook.
/// Returning `None` keeps in-place edits; `Some(value)` replaces the payload, including `Some(Value::Null)`.
pub type ImagesPayloadHook =
    Arc<dyn for<'a> Fn(&'a mut Value, ImagesModel) -> ImagesPayloadHookFuture<'a> + Send + Sync>;

/// Response metadata exposed to an image response hook.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImagesResponseInfo {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
}

/// Future returned by an image response hook.
pub type ImagesResponseHookFuture = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;

/// Async equivalent of Pi's image `onResponse` hook.
pub type ImagesResponseHook =
    Arc<dyn Fn(ImagesResponseInfo, ImagesModel) -> ImagesResponseHookFuture + Send + Sync>;

impl std::fmt::Debug for ImagesOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ImagesOptions")
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field(
                "env",
                &self.env.as_ref().map(|env| env.keys().collect::<Vec<_>>()),
            )
            .field("identity", &self.identity)
            .field(
                "http_client",
                &self.http_client.as_ref().map(|_| "[client]"),
            )
            .field("headers", &self.headers)
            .field("timeout", &self.timeout)
            .field("max_retries", &self.max_retries)
            .field("max_retry_delay", &self.max_retry_delay)
            .field("aspect_ratio", &self.aspect_ratio)
            .field("size", &self.size)
            .field("cancellation", &self.cancellation)
            .field("on_payload", &self.on_payload.as_ref().map(|_| "[hook]"))
            .field("on_response", &self.on_response.as_ref().map(|_| "[hook]"))
            .finish()
    }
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_output: Option<u64>,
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

    fn abort(&mut self) {
        self.stop_reason = ImagesStopReason::Aborted;
        self.error_message = Some("Request aborted".to_owned());
    }
}

/// Generate images using the protocol declared by the selected model.
///
/// The response always uses `AssistantImages`, including authentication,
/// transport, HTTP, and response-decoding failures.
pub async fn generate_images(
    model: &ImagesModel,
    context: &ImagesContext,
    options: &ImagesOptions,
) -> AssistantImages {
    let mut result = AssistantImages::new(model);

    if options
        .cancellation
        .as_ref()
        .is_some_and(CancellationToken::is_cancelled)
    {
        result.abort();
        return result;
    }

    let api = match model.api.as_str() {
        OPENAI_IMAGES_API => ImageApi::OpenAi,
        "pi-image" => ImageApi::Radius,
        OPENROUTER_CHAT_IMAGES_API => ImageApi::Chat,
        // Older Radius gateways may still publish chat image models under the original API name.
        OPENROUTER_IMAGES_API if model.provider == "radius" => ImageApi::Chat,
        OPENROUTER_IMAGES_API => ImageApi::Direct,
        _ => {
            fail_or_abort(
                &mut result,
                options,
                format!("Unsupported image API: {}", model.api),
            );
            return result;
        }
    };

    let Some(api_key) = options.api_key.as_deref().filter(|key| !key.is_empty()) else {
        fail_or_abort(
            &mut result,
            options,
            format!("No API key for provider: {}", model.provider),
        );
        return result;
    };

    let client = if let Some(client) = &options.http_client {
        client.clone()
    } else {
        // Share the runtime's default client so repeated image requests reuse
        // warm connections instead of paying a TLS handshake each time.
        let client = if matches!(api, ImageApi::OpenAi) {
            Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .build()
        } else {
            crate::runtime::provider::http_client::shared_default_client()
        };
        match client {
            Ok(client) => client,
            Err(error) => {
                fail_or_abort(
                    &mut result,
                    options,
                    format!("create image generation HTTP client: {error}"),
                );
                return result;
            }
        }
    };

    let (path, mut body) = match api.request(model, context, options) {
        Ok(request) => request,
        Err(error) => {
            fail_or_abort(&mut result, options, error);
            return result;
        }
    };
    if let Some(on_payload) = &options.on_payload {
        match on_payload(&mut body, model.clone()).await {
            Ok(Some(next_body)) => body = next_body,
            Ok(None) => {}
            Err(error) => {
                fail_or_abort(&mut result, options, error);
                return result;
            }
        }
    }
    // Validate headers after the payload hook so it can observe the logical request even
    // when an invalid header prevents the HTTP request from being sent.
    let headers = match request_headers(model, options) {
        Ok(headers) => headers,
        Err(error) => {
            fail_or_abort(&mut result, options, error);
            return result;
        }
    };
    let endpoint = format!("{}/{path}", model.base_url.trim_end_matches('/'));
    let response =
        match send_with_retry(&client, &endpoint, api_key, &headers, &body, api, options).await {
            Ok(response) => response,
            Err(ImageRequestError::Aborted) => {
                result.abort();
                return result;
            }
            Err(ImageRequestError::Request(error)) => {
                fail_or_abort(
                    &mut result,
                    options,
                    format!("send {} image request: {error}", model.provider),
                );
                return result;
            }
            Err(ImageRequestError::ResponseBody { status, error }) => {
                let message = if status.is_success() {
                    error.to_string()
                } else {
                    format!("{} {error}", status.as_u16())
                };
                fail_or_abort(&mut result, options, message);
                return result;
            }
            Err(ImageRequestError::RetryDelay(error)) => {
                fail_or_abort(&mut result, options, error);
                return result;
            }
        };

    let status = response.status;
    let response_headers = response.headers;
    let response_body = response.body;
    if !status.is_success() {
        fail_or_abort(
            &mut result,
            options,
            format_http_error(status, &response_body),
        );
        return result;
    }

    // A JSON response may arrive with a vendor-specific content type or a UTF-8 BOM.
    let json_response = response_body
        .strip_prefix('\u{feff}')
        .unwrap_or(&response_body);
    let response: Value = match serde_json::from_str(json_response) {
        Ok(response) => response,
        Err(error) => {
            fail_or_abort(
                &mut result,
                options,
                format!("parse {} image response: {error}", model.provider),
            );
            return result;
        }
    };

    if let Err(error) = call_response_hook(options, model, status.as_u16(), &response_headers).await
    {
        fail_or_abort(&mut result, options, error);
        return result;
    }

    match api.parse_response(&mut result, &response, model) {
        Ok(output) => result.output = output,
        Err(error) => fail_or_abort(&mut result, options, error),
    }
    result
}

#[derive(Clone, Copy)]
enum ImageApi {
    OpenAi,
    Chat,
    Direct,
    Radius,
}

impl ImageApi {
    fn request(
        self,
        model: &ImagesModel,
        context: &ImagesContext,
        options: &ImagesOptions,
    ) -> Result<(&'static str, Value), String> {
        let aspect_ratio = options.aspect_ratio.as_deref().filter(|v| !v.is_empty());
        let size = options.size.as_deref().filter(|v| !v.is_empty());
        match self {
            Self::Chat => {
                let content = context
                    .input
                    .iter()
                    .map(openrouter_content)
                    .collect::<Vec<_>>();
                let modalities = if model.output.contains(&ImageModality::Text) {
                    json!(["image", "text"])
                } else {
                    json!(["image"])
                };
                let mut body = json!({
                    "model": model.id,
                    "messages": [{ "role": "user", "content": content }],
                    "stream": false,
                    "modalities": modalities,
                });
                if let Some(ratio) = aspect_ratio {
                    body["image_config"]["aspect_ratio"] = json!(ratio);
                }
                if let Some(size) = size {
                    body["image_config"]["image_size"] = json!(size);
                }
                Ok(("chat/completions", body))
            }
            Self::Direct | Self::OpenAi => {
                let mut text = Vec::new();
                let mut references = Vec::new();
                for item in &context.input {
                    match item {
                        ImagesInputContent::Text { text: prompt } => text.push(prompt.as_str()),
                        ImagesInputContent::Image { .. } => {
                            references.push(openrouter_content(item))
                        }
                    }
                }
                let prompt = text.join("\n\n");
                let prompt = prompt.trim();
                if prompt.is_empty() {
                    return Err("Image generation requires a text prompt".to_owned());
                }
                if matches!(self, Self::OpenAi) {
                    if !references.is_empty() {
                        return Err("Image generation accepts text only. Reference images require the edits endpoint.".to_owned());
                    }
                    if aspect_ratio.is_some() {
                        return Err(
                            "Use size in pixels (e.g. 1536x1024) instead of aspectRatio".to_owned()
                        );
                    }
                    let mut body = json!({"model": model.id, "prompt": prompt, "n": 1, "output_format": "png"});
                    if let Some(size) = size {
                        body["size"] = json!(size);
                    }
                    if let Some(quality) = &options.quality {
                        body["quality"] = json!(quality);
                    }
                    return Ok(("images/generations", body));
                }
                let mut body =
                    json!({"model": model.id, "prompt":prompt, "response_format":"b64_json"});
                if let Some(ratio) = aspect_ratio {
                    body["aspect_ratio"] = json!(ratio);
                }
                if let Some(size) = size {
                    body["resolution"] = json!(size);
                }
                if !references.is_empty() {
                    body["input_references"] = Value::Array(references);
                }
                Ok(("images", body))
            }
            Self::Radius => {
                if !model.input.contains(&ImagesInputModality::Image)
                    && context
                        .input
                        .iter()
                        .any(|item| matches!(item, ImagesInputContent::Image { .. }))
                {
                    return Err(format!(
                        "Model {}/{} does not accept image input",
                        model.provider, model.id
                    ));
                }
                let mut body = json!({"model":model.id, "context":context});
                if let Some(ratio) = &options.aspect_ratio {
                    body["options"]["aspectRatio"] = json!(ratio);
                }
                if let Some(size) = &options.size {
                    body["options"]["size"] = json!(size);
                }
                if let Some(session_id) = &options.session_id {
                    body["options"]["sessionId"] = json!(session_id);
                }
                if let Some(metadata) = &options.metadata {
                    body["options"]["metadata"] = json!(metadata);
                }
                Ok(("image", body))
            }
        }
    }

    fn parse_response(
        self,
        result: &mut AssistantImages,
        response: &Value,
        model: &ImagesModel,
    ) -> Result<Vec<ImagesOutputContent>, String> {
        // Even a malformed or filtered response can be billed. Do not expose partial output.
        result.usage =
            response
                .get("usage")
                .filter(|u| u.is_object())
                .and_then(|usage| match self {
                    Self::Radius => parse_radius_usage(usage, &model.cost),
                    Self::Chat | Self::Direct | Self::OpenAi => {
                        Some(parse_usage(usage, &model.cost, self))
                    }
                });
        match self {
            Self::Chat => {
                result.response_id = response["id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned);
                parse_chat_images(response)
            }
            Self::OpenAi => {
                if let Some(model) = response["model"].as_str().filter(|id| !id.is_empty()) {
                    result.model = model.to_owned();
                }
                parse_direct_images(response, Some("image/png"))
            }
            Self::Direct => parse_direct_images(response, None),
            Self::Radius => {
                result.response_id = response["responseId"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned);
                let blocks = response["output"]
                    .as_array()
                    .ok_or_else(|| "Radius returned no output blocks".to_owned())?;
                blocks
                    .iter()
                    .enumerate()
                    .map(|(index, block)| {
                        let block = <ImagesOutputContent as Deserialize>::deserialize(block)
                            .map_err(|err| format!("Invalid Radius output block {index}: {err}"))?;
                        if let ImagesOutputContent::Image { mime_type, data } = &block
                            && (data.is_empty() || mime_type.is_empty())
                        {
                            return Err(format!("Invalid Radius image block {index}"));
                        }
                        Ok(block)
                    })
                    .collect()
            }
        }
    }
}

fn openrouter_content(item: &ImagesInputContent) -> Value {
    match item {
        ImagesInputContent::Text { text } => json!({"type":"text","text":text}),
        ImagesInputContent::Image { mime_type, data } => json!({
            "type":"image_url",
            "image_url":{"url":format!("data:{mime_type};base64,{data}")}
        }),
    }
}

fn openrouter_error(error: &Value) -> Option<String> {
    if let Some(message) = error["message"]
        .as_str()
        .map(str::trim)
        .filter(|m| !m.is_empty())
    {
        return Some(message.to_owned());
    }
    match &error["code"] {
        Value::String(code) if !code.trim().is_empty() => {
            Some(format!("Provider error ({})", code.trim()))
        }
        Value::Number(code) => Some(format!("Provider error ({code})")),
        _ => None,
    }
}

fn parse_chat_images(response: &Value) -> Result<Vec<ImagesOutputContent>, String> {
    let choice = &response["choices"][0];
    if let Some(error) =
        openrouter_error(&choice["error"]).or_else(|| openrouter_error(&response["error"]))
    {
        return Err(error);
    }
    if !choice.is_object() {
        return Err("Provider returned no choices".to_owned());
    }
    if let Some(reason) = choice["finish_reason"]
        .as_str()
        .filter(|r| !matches!(*r, "" | "stop" | "end"))
    {
        let native = choice["native_finish_reason"]
            .as_str()
            .filter(|n| !n.is_empty() && *n != reason);
        return Err(match native {
            Some(native) => {
                format!("Provider finish_reason: {reason} (native_finish_reason: {native})")
            }
            None => format!("Provider finish_reason: {reason}"),
        });
    }
    let message = &choice["message"];
    let mut output = Vec::new();
    if let Some(text) = message["content"].as_str().filter(|t| !t.is_empty()) {
        output.push(ImagesOutputContent::Text {
            text: text.to_owned(),
        });
    }
    if let Some(images) = message["images"].as_array() {
        for image in images {
            let image_url = &image["image_url"];
            if let Some(url) = image_url.as_str().or_else(|| image_url["url"].as_str())
                && let Some((mime_type, data)) = parse_base64_data_url(url)
            {
                output.push(ImagesOutputContent::Image {
                    mime_type: mime_type.to_owned(),
                    data: data.to_owned(),
                });
            }
        }
    }
    Ok(output)
}

fn parse_direct_images(
    response: &Value,
    default_mime: Option<&str>,
) -> Result<Vec<ImagesOutputContent>, String> {
    if let Some(error) = openrouter_error(&response["error"]) {
        return Err(error);
    }
    let mut output = Vec::new();
    for item in response["data"].as_array().into_iter().flatten() {
        let Some(encoded) = item["b64_json"].as_str().filter(|v| !v.is_empty()) else {
            continue;
        };
        let (mime_type, data) = match parse_base64_data_url(encoded) {
            Some(parts) => parts,
            None => {
                let mime_type = item["media_type"]
                    .as_str()
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                    .or(default_mime)
                    .ok_or_else(|| "Provider returned an image without a media type".to_owned())?;
                (mime_type, encoded)
            }
        };
        output.push(ImagesOutputContent::Image {
            mime_type: mime_type.to_owned(),
            data: data.to_owned(),
        });
    }
    if output.is_empty() {
        return Err("Provider returned no inline image data".to_owned());
    }
    Ok(output)
}

/// Generate images using the same provider credential sources as Pi's
/// `Models.generateImages`: an explicit request key, Pi's stored provider
/// credential, then the provider's declared environment variables.
///
/// [`generate_images`] remains the low-level adapter entry point and accepts
/// credentials only through [`ImagesOptions::api_key`]. This helper provides
/// the higher-level credential resolution Pi performs before dispatching to
/// that adapter.
pub async fn generate_images_with_pi_credentials(
    model: &ImagesModel,
    context: &ImagesContext,
    options: &ImagesOptions,
) -> AssistantImages {
    if options
        .cancellation
        .as_ref()
        .is_some_and(CancellationToken::is_cancelled)
    {
        let mut result = AssistantImages::new(model);
        result.abort();
        return result;
    }

    // Pi first resolves the owning provider and checks that it has an image
    // handler. The concrete API implementation is selected after auth.
    let Some(provider) = crate::runtime::all_providers()
        .iter()
        .find(|provider| provider.id == model.provider)
    else {
        let mut result = AssistantImages::new(model);
        result.fail(format!("Unknown provider: {}", model.provider));
        return result;
    };
    if provider.image_apis.is_empty() {
        let mut result = AssistantImages::new(model);
        result.fail(format!(
            "Provider {} does not support image generation",
            model.provider
        ));
        return result;
    }

    // Models.generateImages validates the provider implementation before it
    // applies explicit or stored credentials. Keep that check even when the
    // caller supplied an API key. API-specific dispatch happens only after
    // auth, matching createProvider's per-API image implementation lookup.
    if options
        .api_key
        .as_deref()
        .is_some_and(|api_key| !api_key.is_empty())
    {
        if !provider.image_apis.contains(&model.api.as_str()) {
            let mut result = AssistantImages::new(model);
            result.fail(format!(
                "Provider {} has no image generation implementation for {:?}",
                model.provider, model.api
            ));
            return result;
        }
        return generate_images(model, context, options).await;
    }

    // `apiKey: ""` is still an explicit override in Pi. It bypasses stored
    // credentials, checks provider env auth, and then remains the request key
    // (so a configured provider returns the adapter's missing-key error).
    let explicit_empty_api_key = options.api_key.as_deref() == Some("");
    let api_key = if explicit_empty_api_key {
        provider.api_key_env.iter().find_map(|name| {
            options
                .env
                .as_ref()
                .and_then(|env| env.get(*name))
                .filter(|value| !value.is_empty())
                .cloned()
                .or_else(|| env::var(name).ok().filter(|value| !value.is_empty()))
        })
    } else {
        match crate::runtime::provider::resolve_pi_credential_token_with_env(
            &model.provider,
            options.env.as_ref(),
        )
        .await
        {
            Ok(Some(api_key)) if !api_key.is_empty() => Some(api_key),
            Ok(_) => provider.api_key_env.iter().find_map(|name| {
                options
                    .env
                    .as_ref()
                    .and_then(|env| env.get(*name))
                    .filter(|value| !value.is_empty())
                    .cloned()
                    .or_else(|| env::var(name).ok().filter(|value| !value.is_empty()))
            }),
            Err(error) => {
                let mut result = AssistantImages::new(model);
                if options
                    .cancellation
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled)
                {
                    result.abort();
                } else {
                    result.fail(format!(
                        "resolve credentials for provider {}: {error:#}",
                        model.provider
                    ));
                }
                return result;
            }
        }
    };

    let Some(api_key) = api_key else {
        let mut result = AssistantImages::new(model);
        result.fail(format!("Provider is not configured: {}", model.provider));
        return result;
    };

    if !provider.image_apis.contains(&model.api.as_str()) {
        let mut result = AssistantImages::new(model);
        result.fail(format!(
            "Provider {} has no image generation implementation for {:?}",
            model.provider, model.api
        ));
        return result;
    }

    let mut resolved_options = options.clone();
    resolved_options.api_key = if explicit_empty_api_key {
        Some(String::new())
    } else {
        Some(api_key)
    };
    generate_images(model, context, &resolved_options).await
}

fn fail_or_abort(
    result: &mut AssistantImages,
    options: &ImagesOptions,
    message: impl Into<String>,
) {
    if options
        .cancellation
        .as_ref()
        .is_some_and(CancellationToken::is_cancelled)
    {
        result.abort();
    } else {
        result.fail(message);
    }
}

async fn call_response_hook(
    options: &ImagesOptions,
    model: &ImagesModel,
    status: u16,
    headers: &BTreeMap<String, String>,
) -> Result<(), String> {
    if let Some(on_response) = &options.on_response {
        on_response(
            ImagesResponseInfo {
                status,
                headers: headers.clone(),
            },
            model.clone(),
        )
        .await?;
    }
    Ok(())
}

struct ImageHttpResponse {
    status: reqwest::StatusCode,
    headers: BTreeMap<String, String>,
    body: String,
}

enum ImageRequestError {
    Aborted,
    Request(reqwest::Error),
    ResponseBody {
        status: reqwest::StatusCode,
        error: reqwest::Error,
    },
    RetryDelay(String),
}

async fn send_with_retry(
    client: &Client,
    endpoint: &str,
    api_key: &str,
    headers: &HeaderMap,
    body: &Value,
    api: ImageApi,
    options: &ImagesOptions,
) -> Result<ImageHttpResponse, ImageRequestError> {
    let max_retries = options.max_retries.unwrap_or(match api {
        ImageApi::Radius => 2,
        ImageApi::Chat | ImageApi::Direct | ImageApi::OpenAi => 0,
    });
    let mut retry_index = 0;

    loop {
        if options
            .cancellation
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(ImageRequestError::Aborted);
        }

        let request = client
            .post(endpoint)
            .timeout(options.timeout.unwrap_or(DEFAULT_REQUEST_TIMEOUT))
            .bearer_auth(api_key)
            .header(ACCEPT, "application/json")
            .headers(headers.clone())
            // OpenAI SDK adds the JSON encoder's body headers after client
            // default headers, so caller Content-Type values cannot override it.
            .header(CONTENT_TYPE, "application/json")
            .json(body);
        let response = match send_cancellable(request, options.cancellation.as_ref()).await {
            Ok(response) => response,
            Err(ImageRequestError::Request(error))
                if retry_index < max_retries && !error.is_builder() =>
            {
                pause_before_retry(retry_index, None, options).await?;
                retry_index += 1;
                continue;
            }
            Err(error) => return Err(error),
        };

        let status = response.status();
        let response_headers = response.headers().clone();
        let body_text = match read_response_cancellable(response, options.cancellation.as_ref())
            .await
        {
            Ok(body) => body,
            Err(ImageRequestError::Request(error))
                if retry_index < max_retries
                    && !status.is_success()
                    && is_retryable_status(status, &response_headers)
                    && !error.is_builder() =>
            {
                let provider_error = format!("{} {error}", status.as_u16());
                let retry_after =
                    retry_after_delay(&response_headers, options.max_retry_delay, &provider_error)
                        .map_err(ImageRequestError::RetryDelay)?;
                pause_before_retry(retry_index, retry_after, options).await?;
                retry_index += 1;
                continue;
            }
            Err(ImageRequestError::Request(error)) => {
                return Err(ImageRequestError::ResponseBody { status, error });
            }
            Err(error) => return Err(error),
        };

        if !status.is_success()
            && retry_index < max_retries
            && is_retryable_status(status, &response_headers)
        {
            let provider_error = openai_sdk_error_message(status, &body_text);
            let retry_after =
                retry_after_delay(&response_headers, options.max_retry_delay, &provider_error)
                    .map_err(ImageRequestError::RetryDelay)?;
            pause_before_retry(retry_index, retry_after, options).await?;
            retry_index += 1;
            continue;
        }

        let mut headers = BTreeMap::<String, String>::new();
        for (name, value) in &response_headers {
            if let Ok(value) = value.to_str() {
                let name = name.as_str().to_owned();
                headers
                    .entry(name.clone())
                    .and_modify(|combined| {
                        match name.as_str() {
                            // Fetch combines Cookie request/response values with a semicolon.
                            "cookie" => {
                                combined.push_str("; ");
                                combined.push_str(value);
                            }
                            // Fetch exposes each Set-Cookie value separately. Pi's
                            // headersToRecord assignment leaves the last one in its record.
                            "set-cookie" => *combined = value.to_owned(),
                            _ => {
                                combined.push_str(", ");
                                combined.push_str(value);
                            }
                        }
                    })
                    .or_insert_with(|| value.to_owned());
            }
        }
        return Ok(ImageHttpResponse {
            status,
            headers,
            body: body_text,
        });
    }
}

async fn send_cancellable(
    request: reqwest::RequestBuilder,
    cancellation: Option<&CancellationToken>,
) -> Result<reqwest::Response, ImageRequestError> {
    let Some(cancellation) = cancellation else {
        return request.send().await.map_err(ImageRequestError::Request);
    };
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(ImageRequestError::Aborted),
        response = request.send() => response.map_err(ImageRequestError::Request),
    }
}

async fn read_response_cancellable(
    response: reqwest::Response,
    cancellation: Option<&CancellationToken>,
) -> Result<String, ImageRequestError> {
    let Some(cancellation) = cancellation else {
        return response.text().await.map_err(ImageRequestError::Request);
    };
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(ImageRequestError::Aborted),
        body = response.text() => body.map_err(ImageRequestError::Request),
    }
}

async fn pause_before_retry(
    retry_index: u32,
    retry_after: Option<Duration>,
    options: &ImagesOptions,
) -> Result<(), ImageRequestError> {
    let delay = retry_after.unwrap_or_else(|| backoff_delay(retry_index));
    if let Some(cancellation) = &options.cancellation {
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(ImageRequestError::Aborted),
            _ = sleep(delay) => Ok(()),
        }
    } else {
        sleep(delay).await;
        Ok(())
    }
}

fn is_retryable_status(status: reqwest::StatusCode, headers: &HeaderMap) -> bool {
    match headers
        .get("x-should-retry")
        .and_then(|value| value.to_str().ok())
    {
        Some("true") => true,
        Some("false") => false,
        _ => {
            status == reqwest::StatusCode::REQUEST_TIMEOUT
                || status == reqwest::StatusCode::CONFLICT
                || status == reqwest::StatusCode::TOO_MANY_REQUESTS
                || status.as_u16() >= 500
        }
    }
}

fn retry_after_delay(
    headers: &HeaderMap,
    max_retry_delay: Option<Duration>,
    provider_error: &str,
) -> Result<Option<Duration>, String> {
    let retry_after_ms = headers
        .get("retry-after-ms")
        .and_then(|value| value.to_str().ok())
        .and_then(parse_float_prefix)
        .filter(|value| value.is_finite());
    if let Some(delay_ms) = retry_after_ms {
        let delay = duration_from_millis(delay_ms.max(0.0)).unwrap_or(Duration::MAX);
        return validate_retry_delay(delay, max_retry_delay, provider_error).map(Some);
    }

    let retry_after = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok());
    let Some(retry_after) = retry_after else {
        return Ok(None);
    };
    if let Some(delay_seconds) = parse_float_prefix(retry_after).filter(|value| value.is_finite()) {
        let delay = duration_from_seconds(delay_seconds.max(0.0)).unwrap_or(Duration::MAX);
        return validate_retry_delay(delay, max_retry_delay, provider_error).map(Some);
    }

    let Some(delay) = parse_http_date_delay(retry_after) else {
        return Ok(None);
    };

    validate_retry_delay(delay, max_retry_delay, provider_error).map(Some)
}

fn validate_retry_delay(
    delay: Duration,
    max_retry_delay: Option<Duration>,
    provider_error: &str,
) -> Result<Duration, String> {
    let max_delay = max_retry_delay.unwrap_or(Duration::from_secs(60));
    if !max_delay.is_zero() && delay > max_delay {
        return Err(format!(
            "Server requested {}s retry delay (max: {}s). {provider_error}",
            delay.as_secs_f64().ceil(),
            max_delay.as_secs_f64().ceil()
        ));
    }
    Ok(delay)
}

/// JavaScript's `Number.parseFloat` accepts a numeric prefix rather than
/// requiring the entire HTTP header to be a Rust `f64` literal.
fn parse_float_prefix(value: &str) -> Option<f64> {
    let value = value.trim_start_matches(is_ecmascript_whitespace);
    let bytes = value.as_bytes();
    let mut end = 0;
    if bytes
        .first()
        .is_some_and(|byte| matches!(*byte, b'+' | b'-'))
    {
        end += 1;
    }
    if bytes
        .get(end..)
        .is_some_and(|remaining| remaining.starts_with(b"Infinity"))
    {
        return Some(if bytes.first() == Some(&b'-') {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        });
    }

    let mut digits = 0;
    while bytes.get(end).is_some_and(u8::is_ascii_digit) {
        end += 1;
        digits += 1;
    }
    if bytes.get(end) == Some(&b'.') {
        end += 1;
        while bytes.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        return None;
    }

    let mantissa_end = end;
    if bytes
        .get(end)
        .is_some_and(|byte| matches!(*byte, b'e' | b'E'))
    {
        let mut exponent_end = end + 1;
        if bytes
            .get(exponent_end)
            .is_some_and(|byte| matches!(*byte, b'+' | b'-'))
        {
            exponent_end += 1;
        }
        let exponent_start = exponent_end;
        while bytes.get(exponent_end).is_some_and(u8::is_ascii_digit) {
            exponent_end += 1;
        }
        if exponent_end > exponent_start {
            end = exponent_end;
        } else {
            end = mantissa_end;
        }
    }

    value[..end].parse().ok()
}

fn duration_from_millis(value: f64) -> Option<Duration> {
    duration_from_seconds(value / 1_000.0)
}

fn duration_from_seconds(value: f64) -> Option<Duration> {
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    if value >= Duration::MAX.as_secs_f64() {
        return Some(Duration::MAX);
    }
    Duration::try_from_secs_f64(value).ok()
}

fn parse_http_date_delay(value: &str) -> Option<Duration> {
    fn parse_month(value: &str) -> Option<i64> {
        match value {
            "Jan" => Some(1),
            "Feb" => Some(2),
            "Mar" => Some(3),
            "Apr" => Some(4),
            "May" => Some(5),
            "Jun" => Some(6),
            "Jul" => Some(7),
            "Aug" => Some(8),
            "Sep" => Some(9),
            "Oct" => Some(10),
            "Nov" => Some(11),
            "Dec" => Some(12),
            _ => None,
        }
    }

    let value = value.trim_matches(is_ecmascript_whitespace);
    let (day, month, year, time) = if let Some((_, date_and_time)) = value.split_once(", ") {
        let fields = date_and_time.split_ascii_whitespace().collect::<Vec<_>>();
        if fields.first().is_some_and(|date| date.contains('-')) {
            // Obsolete RFC 850: Sunday, 06-Nov-94 08:49:37 GMT.
            if fields.len() != 3 || !fields[2].eq_ignore_ascii_case("GMT") {
                return None;
            }
            let mut date = fields[0].split('-');
            let day = date.next()?.parse::<i64>().ok()?;
            let month = parse_month(date.next()?)?;
            let short_year = date.next()?.parse::<i64>().ok()?;
            if date.next().is_some() || !(0..=99).contains(&short_year) {
                return None;
            }
            let year = if short_year < 50 {
                2_000 + short_year
            } else {
                1_900 + short_year
            };
            (day, month, year, fields[1])
        } else {
            // IMF-fixdate: Sun, 06 Nov 1994 08:49:37 GMT.
            if fields.len() != 5 || !fields[4].eq_ignore_ascii_case("GMT") {
                return None;
            }
            (
                fields[0].parse::<i64>().ok()?,
                parse_month(fields[1])?,
                fields[2].parse::<i64>().ok()?,
                fields[3],
            )
        }
    } else {
        // ANSI C asctime: Sun Nov  6 08:49:37 1994.
        let fields = value.split_ascii_whitespace().collect::<Vec<_>>();
        if fields.len() != 5 {
            return None;
        }
        (
            fields[2].parse::<i64>().ok()?,
            parse_month(fields[1])?,
            fields[4].parse::<i64>().ok()?,
            fields[3],
        )
    };

    let mut time = time.split(':');
    let hour = time.next()?.parse::<i64>().ok()?;
    let minute = time.next()?.parse::<i64>().ok()?;
    let second = time.next()?.parse::<i64>().ok()?;
    if time.next().is_some() || !(1601..=9999).contains(&year) || !(1..=31).contains(&day) {
        return None;
    }
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=60).contains(&second) {
        return None;
    }

    // Convert the Gregorian date to Unix days without adding a date-time dependency.
    let adjusted_year = year - if month <= 2 { 1 } else { 0 };
    let era = adjusted_year.div_euclid(400);
    let year_of_era = adjusted_year - era * 400;
    let shifted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let unix_days = era * 146_097 + day_of_era - 719_468;
    let target_seconds = unix_days * 86_400 + hour * 3_600 + minute * 60 + second;
    let now_seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs()
        .min(i64::MAX as u64) as i64;
    Some(Duration::from_secs(
        target_seconds.saturating_sub(now_seconds).max(0) as u64,
    ))
}

fn backoff_delay(retry_index: u32) -> Duration {
    let base_seconds = (0.5_f64 * 2_f64.powi(retry_index.min(4) as i32)).min(8.0);
    // Pi's retry helper randomizes each retry in the range [0.75, 1.0) of
    // the exponential delay. Mix the clock with an atomic sequence so
    // concurrent requests do not all use the same deterministic delay.
    static JITTER_SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or_default();
    let sequence = JITTER_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let mut sample = now
        ^ sequence.wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ u64::from(retry_index).wrapping_mul(0xD1B5_4A32_D192_ED03);
    sample ^= sample >> 12;
    sample ^= sample << 25;
    sample ^= sample >> 27;
    let jitter = 0.75 + (sample.wrapping_mul(0x2545_F491_4F6C_DD1D) % 2_500) as f64 / 10_000.0;
    Duration::from_secs_f64(base_seconds * jitter)
}

fn request_headers(model: &ImagesModel, options: &ImagesOptions) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
    for (name, value) in images_identity_headers(model, options.identity.as_ref()) {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|error| format!("invalid identity header name: {error}"))?;
        let value = value
            .parse::<HeaderValue>()
            .map_err(|error| format!("invalid identity header value: {error}"))?;
        headers.insert(name, value);
    }
    for (name, value) in &model.headers {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|error| format!("invalid provider header name: {error}"))?;
        let value = value
            .parse::<HeaderValue>()
            .map_err(|error| format!("invalid provider header value: {error}"))?;
        headers.insert(name, value);
    }
    for (name, value) in &options.headers {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|error| format!("invalid provider header name: {error}"))?;
        if let Some(value) = value {
            let value = value
                .parse::<HeaderValue>()
                .map_err(|error| format!("invalid provider header value: {error}"))?;
            headers.insert(name, value);
        } else {
            headers.remove(name);
        }
    }
    Ok(headers)
}

fn images_identity_headers(
    model: &ImagesModel,
    identity: Option<&ImagesClientIdentity>,
) -> BTreeMap<String, String> {
    let identity = identity.cloned().unwrap_or_default();
    let mut headers = BTreeMap::from([("user-agent".to_owned(), identity.format_user_agent())]);
    if (model.provider == "openrouter" || model.base_url.contains("openrouter.ai"))
        && let Some(attribution) = identity.attribution
    {
        headers.insert("HTTP-Referer".to_owned(), attribution.url);
        headers.insert("X-OpenRouter-Title".to_owned(), attribution.name);
        if !attribution.categories.is_empty() {
            headers.insert(
                "X-OpenRouter-Categories".to_owned(),
                attribution.categories.join(","),
            );
        }
    }
    headers
}

fn parse_base64_data_url(url: &str) -> Option<(&str, &str)> {
    let value = url.strip_prefix("data:")?;
    let (mime_type, metadata) = value.split_once(';')?;
    if mime_type.is_empty() {
        return None;
    }
    let data = metadata.strip_prefix("base64,")?;
    // JavaScript's `/^data:([^;]+);base64,(.+)$/` permits a final line
    // terminator because `$` may match immediately before it. The captured
    // base64 data excludes that terminator.
    let data = ["\r\n", "\n", "\r", "\u{2028}", "\u{2029}"]
        .into_iter()
        .find_map(|suffix| data.strip_suffix(suffix))
        .unwrap_or(data);
    if data.is_empty()
        || data
            .chars()
            .any(|character| matches!(character, '\n' | '\r' | '\u{2028}' | '\u{2029}'))
    {
        return None;
    }
    Some((mime_type, data))
}

fn parse_usage(raw: &Value, cost: &ImageModelCost, api: ImageApi) -> ImagesUsage {
    let openai = matches!(api, ImageApi::OpenAi);
    let prompt_tokens = raw
        .get(if openai {
            "input_tokens"
        } else {
            "prompt_tokens"
        })
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached_tokens = raw
        .pointer(if openai {
            "/input_tokens_details/cached_tokens"
        } else {
            "/prompt_tokens_details/cached_tokens"
        })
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
        .get(if openai {
            "output_tokens"
        } else {
            "completion_tokens"
        })
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut usage = ImagesUsage {
        input,
        output,
        cache_read: cache_read_tokens,
        cache_write: cache_write_tokens,
        reasoning: raw
            .pointer("/completion_tokens_details/reasoning_tokens")
            .and_then(Value::as_u64),
        image_output: raw
            .pointer(if openai {
                "/output_tokens_details/image_tokens"
            } else {
                "/completion_tokens_details/image_tokens"
            })
            .and_then(Value::as_u64),
        total_tokens: raw["total_tokens"].as_u64().unwrap_or_default().max(
            input
                .saturating_add(output)
                .saturating_add(cache_read_tokens)
                .saturating_add(cache_write_tokens),
        ),
        ..Default::default()
    };
    usage.cost = estimated_cost(&usage, cost);
    let mut billed = crate::runtime::ProviderUsage::default();
    crate::runtime::provider::apply_openrouter_reported_cost(&mut billed, raw);
    let total = billed.cost.map(|cost| cost.total).or_else(|| {
        // The dedicated endpoint also reports a complete cost without a BYOK flag.
        if matches!(api, ImageApi::Direct) && !raw["is_byok"].is_boolean() {
            raw["cost"].as_f64().filter(|v| v.is_finite() && *v >= 0.0)
        } else {
            None
        }
    });
    if let Some(total) = total {
        usage.cost.total = total;
        usage.cost.total_from_provider = true;
    }
    usage
}

fn parse_radius_usage(raw: &Value, cost: &ImageModelCost) -> Option<ImagesUsage> {
    let billed = raw.get("cost").filter(|value| value["total"].is_number());
    if billed.is_none() && !raw["input"].is_number() && !raw["output"].is_number() {
        return None;
    }
    let mut usage = ImagesUsage {
        input: raw["input"].as_u64().unwrap_or_default(),
        output: raw["output"].as_u64().unwrap_or_default(),
        cache_read: raw["cacheRead"].as_u64().unwrap_or_default(),
        cache_write: raw["cacheWrite"].as_u64().unwrap_or_default(),
        image_output: raw["imageOutput"].as_u64(),
        reasoning: raw["reasoning"].as_u64(),
        ..Default::default()
    };
    usage.total_tokens = raw["totalTokens"].as_u64().unwrap_or_else(|| {
        usage
            .input
            .saturating_add(usage.output)
            .saturating_add(usage.cache_read)
            .saturating_add(usage.cache_write)
    });
    usage.cost = if let Some(billed) = billed {
        let amount = |key: &str| billed[key].as_f64().unwrap_or_default().max(0.0);
        ImagesCost {
            input: amount("input"),
            output: amount("output"),
            cache_read: amount("cacheRead"),
            cache_write: amount("cacheWrite"),
            total: amount("total"),
            total_from_provider: billed["totalFromProvider"].as_bool().unwrap_or(true),
        }
    } else {
        estimated_cost(&usage, cost)
    };
    Some(usage)
}

fn estimated_cost(usage: &ImagesUsage, cost: &ImageModelCost) -> ImagesCost {
    let input_tokens = usage
        .input
        .saturating_add(usage.cache_read)
        .saturating_add(usage.cache_write);
    let rates = cost
        .tiers
        .iter()
        .filter(|tier| input_tokens > tier.input_tokens_above)
        .max_by_key(|tier| tier.input_tokens_above);
    // If the provider omits the split, price all output as image tokens.
    let image_tokens = usage.image_output.unwrap_or(usage.output).min(usage.output);
    let output_rate = rates.map_or(cost.output, |tier| tier.output);
    let input = token_cost(usage.input, rates.map_or(cost.input, |tier| tier.input));
    let output = token_cost(usage.output - image_tokens, output_rate)
        + token_cost(image_tokens, cost.image_output.unwrap_or(output_rate));
    let cache_read = token_cost(
        usage.cache_read,
        rates.map_or(cost.cache_read, |tier| tier.cache_read),
    );
    let cache_write = token_cost(
        usage.cache_write,
        rates.map_or(cost.cache_write, |tier| tier.cache_write),
    );
    ImagesCost {
        input,
        output,
        cache_read,
        cache_write,
        total: input + output + cache_read + cache_write,
        total_from_provider: false,
    }
}

fn token_cost(tokens: u64, dollars_per_million: f64) -> f64 {
    dollars_per_million * tokens as f64 / 1_000_000.0
}

fn format_http_error(status: reqwest::StatusCode, body: &str) -> String {
    let status = status.as_u16();
    let body = body.strip_prefix('\u{feff}').unwrap_or(body);
    let (sdk_message, sdk_error) = openai_sdk_error(status, body);
    let extracted_body = sdk_error
        .as_ref()
        .filter(|error| matches!(error, Value::Object(object) if !object.is_empty()))
        .map(Value::to_string)
        .map(|body| truncate_error_body(&body));

    // Pi's normalizeProviderError preserves the OpenAI SDK message if it
    // already contains the parsed body; otherwise it displays `status: body`.
    match extracted_body.as_deref() {
        Some(body) if !sdk_message.contains(body) => format!("{status}: {body}"),
        _ => sdk_message,
    }
}

fn openai_sdk_error_message(status: reqwest::StatusCode, body: &str) -> String {
    let body = body.strip_prefix('\u{feff}').unwrap_or(body);
    openai_sdk_error(status.as_u16(), body).0
}

fn openai_sdk_error(status: u16, body: &str) -> (String, Option<Value>) {
    let parsed = serde_json::from_str::<Value>(body).ok();
    let fallback_message = parsed
        .as_ref()
        .filter(|value| !is_javascript_truthy(value))
        .map(|_| body)
        .or_else(|| parsed.is_none().then_some(body))
        .filter(|message| !message.is_empty());
    let sdk_error = parsed.as_ref().and_then(|value| match value {
        Value::Object(object) if object.get("error").is_none_or(Value::is_null) => {
            Some(value.clone())
        }
        Value::Object(object) => object.get("error").cloned(),
        Value::Array(_) => Some(value.clone()),
        _ => None,
    });

    let sdk_message = sdk_error
        .as_ref()
        .and_then(|error| match error {
            Value::Object(object) => object
                .get("message")
                .filter(|message| is_javascript_truthy(message))
                .map(|message| match message {
                    Value::String(message) => message.clone(),
                    other => other.to_string(),
                }),
            _ => None,
        })
        .or_else(|| {
            sdk_error
                .as_ref()
                .filter(|error| is_javascript_truthy(error))
                .map(Value::to_string)
        })
        .or_else(|| fallback_message.map(str::to_owned));
    let sdk_message = match sdk_message {
        Some(message) if !message.is_empty() => format!("{status} {message}"),
        _ => format!("{status} status code (no body)"),
    };
    (sdk_message, sdk_error)
}

/// JavaScript's `String.trim` and `Number.parseFloat` use ECMAScript whitespace.
fn is_ecmascript_whitespace(character: char) -> bool {
    matches!(
        character,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

fn is_javascript_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn truncate_error_body(body: &str) -> String {
    const MAX_ERROR_BODY_UTF16_UNITS: usize = 4000;
    let total_units = body.encode_utf16().count();
    if total_units <= MAX_ERROR_BODY_UTF16_UNITS {
        return body.to_owned();
    }

    // JavaScript string length and Pi's truncation limit count UTF-16 code
    // units. Rust strings cannot end halfway through a surrogate pair, so
    // truncate at the nearest preceding Unicode scalar boundary.
    let mut used_units = 0;
    let mut end = 0;
    for (index, character) in body.char_indices() {
        let next_units = character.len_utf16();
        if used_units + next_units > MAX_ERROR_BODY_UTF16_UNITS {
            break;
        }
        used_units += next_units;
        end = index + character.len_utf8();
    }
    format!(
        "{}... [truncated {} chars]",
        &body[..end],
        total_units - used_units
    )
}

fn timestamp_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        sync::{Arc, Mutex},
    };

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        task::JoinHandle,
    };

    use super::*;

    #[derive(Clone)]
    struct TestRequest {
        path: String,
        headers: BTreeMap<String, String>,
        body: Vec<u8>,
    }

    impl TestRequest {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers.get(name).map(String::as_str)
        }

        fn body_json(&self) -> Value {
            serde_json::from_slice(&self.body).expect("request body is JSON")
        }
    }

    struct TestResponse {
        status: u16,
        headers: BTreeMap<String, String>,
        body: Vec<u8>,
    }

    impl TestResponse {
        fn json(body: &Value) -> Self {
            Self::json_status(200, body)
        }

        fn json_status(status: u16, body: &Value) -> Self {
            Self {
                status,
                headers: BTreeMap::from([(
                    "content-type".to_owned(),
                    "application/json".to_owned(),
                )]),
                body: serde_json::to_vec(body).expect("test JSON serializes"),
            }
        }

        fn with_header(mut self, name: &str, value: &str) -> Self {
            self.headers.insert(name.to_owned(), value.to_owned());
            self
        }
    }

    /// A one-connection-per-script-entry HTTP/1.1 server bound to loopback.
    struct TestHttpServer {
        url: String,
        requests: Arc<Mutex<Vec<TestRequest>>>,
        _task: JoinHandle<()>,
    }

    impl TestHttpServer {
        async fn start(responses: Vec<TestResponse>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind test HTTP server");
            let address = listener.local_addr().expect("read test server address");
            let requests = Arc::new(Mutex::new(Vec::new()));
            let captured = requests.clone();
            let task = tokio::spawn(async move {
                for response in responses {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        return;
                    };
                    let request = read_test_request(&mut stream).await;
                    captured
                        .lock()
                        .expect("request log is not poisoned")
                        .push(request);
                    write_test_response(&mut stream, response).await;
                }
            });
            Self {
                url: format!("http://{address}/v1"),
                requests,
                _task: task,
            }
        }

        fn requests(&self) -> Vec<TestRequest> {
            self.requests
                .lock()
                .expect("request log is not poisoned")
                .clone()
        }

        fn request(&self, index: usize) -> TestRequest {
            self.requests()
                .get(index)
                .unwrap_or_else(|| panic!("missing captured request {index}"))
                .clone()
        }
    }

    async fn read_test_request(stream: &mut TcpStream) -> TestRequest {
        let mut buffer = Vec::new();
        let mut chunk = [0_u8; 4096];
        let header_end = loop {
            if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                break position;
            }
            let count = stream
                .read(&mut chunk)
                .await
                .expect("read test HTTP request");
            assert!(count > 0, "connection closed before request headers");
            buffer.extend_from_slice(&chunk[..count]);
        };
        let header_text = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
        let mut lines = header_text.split("\r\n");
        let request_line = lines.next().expect("request line");
        let path = request_line
            .split_whitespace()
            .nth(1)
            .expect("request path")
            .to_owned();
        let mut headers = BTreeMap::new();
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
            }
        }
        let content_length = headers
            .get("content-length")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        let body_start = header_end + 4;
        while buffer.len() < body_start + content_length {
            let count = stream
                .read(&mut chunk)
                .await
                .expect("read test HTTP request body");
            assert!(count > 0, "connection closed before request body");
            buffer.extend_from_slice(&chunk[..count]);
        }
        TestRequest {
            path,
            headers,
            body: buffer[body_start..body_start + content_length].to_vec(),
        }
    }

    async fn write_test_response(stream: &mut TcpStream, response: TestResponse) {
        let reason = match response.status {
            200 => "OK",
            204 => "No Content",
            400 => "Bad Request",
            429 => "Too Many Requests",
            500 => "Internal Server Error",
            _ => "Test Status",
        };
        let mut head = format!("HTTP/1.1 {} {reason}\r\n", response.status);
        for (name, value) in &response.headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str(&format!(
            "content-length: {}\r\nconnection: close\r\n\r\n",
            response.body.len()
        ));
        stream
            .write_all(head.as_bytes())
            .await
            .expect("write test HTTP response headers");
        stream
            .write_all(&response.body)
            .await
            .expect("write test HTTP response body");
        stream.shutdown().await.expect("close test HTTP response");
    }

    fn model(base_url: &str) -> ImagesModel {
        ImagesModel {
            provider: "openrouter".to_owned(),
            api: "openrouter-chat-images".to_owned(),
            id: "image-test".to_owned(),
            name: "Image Test".to_owned(),
            base_url: base_url.to_owned(),
            input: vec![ImagesInputModality::Text],
            output: vec![ImageModality::Image],
            cost: ImageModelCost::default(),
            headers: BTreeMap::new(),
        }
    }

    fn context() -> ImagesContext {
        ImagesContext {
            input: vec![ImagesInputContent::Text {
                text: "draw a cat".to_owned(),
            }],
        }
    }

    fn options() -> ImagesOptions {
        ImagesOptions {
            api_key: Some("secret".to_owned()),
            ..ImagesOptions::default()
        }
    }

    fn success_body(id: &str) -> Value {
        json!({
            "id": id,
            "choices": [{
                "message": {
                    "content": "hello",
                    "images": [{
                        "image_url": {"url": "data:image/png;base64,QUJD"}
                    }]
                }
            }],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 2,
                "prompt_tokens_details": {"cached_tokens": 4, "cache_write_tokens": 1}
            }
        })
    }

    #[tokio::test]
    async fn request_headers_auth_and_attribution_follow_pi() {
        let server = TestHttpServer::start(vec![TestResponse::json(&success_body("img-1"))]).await;
        let mut images_model = model(&server.url);
        images_model.headers = BTreeMap::from([
            ("x-model-header".to_owned(), "model".to_owned()),
            ("x-removed".to_owned(), "gone".to_owned()),
            ("content-type".to_owned(), "text/plain".to_owned()),
        ]);
        let options = ImagesOptions {
            identity: Some(ClassifierClientIdentity {
                user_agent: Some(crate::runtime::classifier::ClassifierUserAgent::Custom(
                    "vanora-test-agent".to_owned(),
                )),
                version: None,
                attribution: Some(crate::runtime::classifier::ClassifierAttribution {
                    name: "Vanora".to_owned(),
                    url: "https://vanora.test".to_owned(),
                    categories: vec!["cli".to_owned(), "agent".to_owned()],
                }),
            }),
            headers: BTreeMap::from([
                ("x-model-header".to_owned(), Some("request".to_owned())),
                ("x-removed".to_owned(), None),
                ("x-extra".to_owned(), Some("yes".to_owned())),
            ]),
            ..options()
        };
        let result = generate_images(&images_model, &context(), &options).await;
        assert_eq!(result.stop_reason, ImagesStopReason::Stop);
        assert_eq!(result.response_id.as_deref(), Some("img-1"));
        assert_eq!(
            result.output[0],
            ImagesOutputContent::Text {
                text: "hello".to_owned()
            }
        );
        assert_eq!(
            result.output[1],
            ImagesOutputContent::Image {
                mime_type: "image/png".to_owned(),
                data: "QUJD".to_owned()
            }
        );

        let request = server.request(0);
        assert_eq!(request.path, "/v1/chat/completions");
        assert_eq!(request.header("authorization"), Some("Bearer secret"));
        assert_eq!(request.header("accept"), Some("application/json"));
        assert_eq!(request.header("user-agent"), Some("vanora-test-agent"));
        assert_eq!(request.header("http-referer"), Some("https://vanora.test"));
        assert_eq!(request.header("x-openrouter-title"), Some("Vanora"));
        assert_eq!(request.header("x-openrouter-categories"), Some("cli,agent"));
        assert_eq!(request.header("x-model-header"), Some("request"));
        assert_eq!(request.header("x-removed"), None);
        assert_eq!(request.header("x-extra"), Some("yes"));
        assert_eq!(
            request.body_json(),
            json!({
                "model": "image-test",
                "messages": [{"role": "user", "content": [{"type": "text", "text": "draw a cat"}]}],
                "stream": false,
                "modalities": ["image"]
            })
        );
    }

    #[tokio::test]
    async fn plus_json_content_types_are_accepted_and_non_string_ids_are_ignored() {
        let mut body = success_body("img-1");
        body["usage"]["completion_tokens_details"] = json!({"image_tokens":1});
        let mut response = TestResponse::json(&body);
        response.headers.insert(
            "content-type".to_owned(),
            "application/vnd.test+json; charset=utf-8".to_owned(),
        );
        let server = TestHttpServer::start(vec![response]).await;
        let mut chat_model = model(&server.url);
        chat_model.cost.output = 2.0;
        chat_model.cost.image_output = Some(30.0);
        let result = generate_images(&chat_model, &context(), &options()).await;
        assert_eq!(result.stop_reason, ImagesStopReason::Stop);
        assert_eq!(result.response_id.as_deref(), Some("img-1"));
        let usage = result.usage.expect("usage is parsed");
        assert_eq!(usage.input, 6);
        assert_eq!(usage.cache_read, 3);
        assert_eq!(usage.cache_write, 1);
        assert_eq!(usage.output, 2);
        assert_eq!(usage.total_tokens, 12);
        assert!((usage.cost.output - 0.000032).abs() < f64::EPSILON);

        let server = TestHttpServer::start(vec![TestResponse::json(&json!({
            "id": 42,
            "choices": [],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        }))])
        .await;
        let result = generate_images(&model(&server.url), &context(), &options()).await;
        assert_eq!(result.stop_reason, ImagesStopReason::Error);
        assert_eq!(result.response_id, None);
        assert!(result.output.is_empty());
    }

    #[tokio::test]
    async fn retries_honor_retry_after_and_x_should_retry() {
        let server = TestHttpServer::start(vec![
            TestResponse::json_status(429, &json!({"error": {"message": "rate limited"}}))
                .with_header("retry-after-ms", "0"),
            TestResponse::json(&success_body("img-2")),
        ])
        .await;
        let retry_options = ImagesOptions {
            max_retries: Some(1),
            ..options()
        };
        let result = generate_images(&model(&server.url), &context(), &retry_options).await;
        assert_eq!(result.stop_reason, ImagesStopReason::Stop);
        assert_eq!(server.requests().len(), 2, "429 is retried");

        let server = TestHttpServer::start(vec![
            TestResponse::json_status(500, &json!({"error": {"message": "server down"}}))
                .with_header("x-should-retry", "false"),
            TestResponse::json(&success_body("never-used")),
        ])
        .await;
        let retry_options = ImagesOptions {
            max_retries: Some(2),
            ..options()
        };
        let result = generate_images(&model(&server.url), &context(), &retry_options).await;
        assert_eq!(result.stop_reason, ImagesStopReason::Error);
        assert_eq!(
            server.requests().len(),
            1,
            "x-should-retry: false prevents retries"
        );

        let server = TestHttpServer::start(vec![
            TestResponse::json_status(400, &json!({"error": {"message": "bad request"}}))
                .with_header("x-should-retry", "true")
                .with_header("retry-after-ms", "0"),
            TestResponse::json(&success_body("img-3")),
        ])
        .await;
        let retry_options = ImagesOptions {
            max_retries: Some(1),
            ..options()
        };
        let result = generate_images(&model(&server.url), &context(), &retry_options).await;
        assert_eq!(result.stop_reason, ImagesStopReason::Stop);
        assert_eq!(server.requests().len(), 2, "x-should-retry: true retries");

        let server = TestHttpServer::start(vec![
            TestResponse::json_status(429, &json!({"error": {"message": "rate limited"}}))
                .with_header("retry-after", "120"),
        ])
        .await;
        let retry_options = ImagesOptions {
            max_retries: Some(1),
            max_retry_delay: Some(Duration::from_secs(1)),
            ..options()
        };
        let result = generate_images(&model(&server.url), &context(), &retry_options).await;
        assert_eq!(result.stop_reason, ImagesStopReason::Error);
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn forwards_aspect_ratio_and_size_as_image_config() {
        let server = TestHttpServer::start(vec![TestResponse::json(&json!({
            "id": "img-1",
            "choices": [{"message": {"content": "ok"}}]
        }))])
        .await;
        let opts = ImagesOptions {
            aspect_ratio: Some("16:9".to_owned()),
            size: Some("2K".to_owned()),
            ..options()
        };
        let result = generate_images(&model(&server.url), &context(), &opts).await;
        assert_eq!(result.stop_reason, ImagesStopReason::Stop);
        let body = server.request(0).body_json();
        assert_eq!(
            body["image_config"],
            json!({"aspect_ratio": "16:9", "image_size": "2K"})
        );
    }

    #[tokio::test]
    async fn vanora_images_request_png_and_accept_inline_output_without_media_type() {
        let server = TestHttpServer::start(vec![TestResponse::json(&json!({
            "model": "gpt-image-2-codex", "data": [{"b64_json":"QUJD"}],
            "usage": {"input_tokens": 12, "output_tokens": 500, "input_tokens_details":{"cached_tokens": 2}}
        }))]).await;
        let mut model = model(&server.url);
        model.provider = "vanora".into();
        model.api = OPENAI_IMAGES_API.into();
        let opts = ImagesOptions {
            size: Some("1536x1024".into()),
            quality: Some("high".into()),
            ..options()
        };
        let result = generate_images_with_pi_credentials(&model, &context(), &opts).await;
        assert_eq!(
            result.stop_reason,
            ImagesStopReason::Stop,
            "{:?}",
            result.error_message
        );
        let request = server.request(0);
        assert_eq!(request.path, "/v1/images/generations");
        assert_eq!(request.header("authorization"), Some("Bearer secret"));
        assert_eq!(
            request.body_json(),
            json!({"model":"image-test","prompt":"draw a cat","size":"1536x1024","quality":"high","n":1,"output_format":"png"})
        );
        assert_eq!(result.model, "gpt-image-2-codex");
        assert_eq!(
            result.output,
            vec![ImagesOutputContent::Image {
                mime_type: "image/png".into(),
                data: "QUJD".into()
            }]
        );
        let usage = result.usage.unwrap();
        assert_eq!((usage.input, usage.cache_read, usage.output), (10, 2, 500));
    }

    #[tokio::test]
    async fn direct_images_use_inline_references_and_keep_billed_cost_on_invalid_output() {
        let server = TestHttpServer::start(vec![
            TestResponse::json(&json!({
                "data": [{"b64_json":"QUJD","media_type":"image/webp"}, {"b64_json":"data:image/png;base64,REVG"}],
                "usage": {"cost":0.42}
            })),
            TestResponse::json(&json!({
                "data": [{"b64_json":"QUJD","media_type":"image/webp"}, {"b64_json":"REVG"}],
                "usage": {"cost":0.55}
            })),
        ]).await;
        let mut model = model(&server.url);
        model.api = "openrouter-images".into();
        model.input.push(ImagesInputModality::Image);
        let mut input = context();
        input.input.push(ImagesInputContent::Image {
            mime_type: "image/png".into(),
            data: "AA==".into(),
        });
        input.input.push(ImagesInputContent::Text {
            text: " outside ".into(),
        });
        let options = ImagesOptions {
            aspect_ratio: Some("3:2".into()),
            size: Some("2K".into()),
            ..options()
        };
        let result = generate_images_with_pi_credentials(&model, &input, &options).await;
        let request = server.request(0);
        assert_eq!(request.path, "/v1/images");
        assert_eq!(
            request.body_json(),
            json!({
                "model":"image-test","prompt":"draw a cat\n\n outside","response_format":"b64_json",
                "aspect_ratio":"3:2","resolution":"2K",
                "input_references":[{"type":"image_url","image_url":{"url":"data:image/png;base64,AA=="}}]
            })
        );
        assert_eq!(result.stop_reason, ImagesStopReason::Stop);
        assert_eq!(result.usage.unwrap().cost.total, 0.42);
        assert_eq!(
            serde_json::to_value(result.output).unwrap(),
            json!([
                {"type":"image","mimeType":"image/webp","data":"QUJD"},
                {"type":"image","mimeType":"image/png","data":"REVG"}
            ])
        );
        let failed = generate_images(&model, &input, &options).await;
        assert_eq!(failed.stop_reason, ImagesStopReason::Error);
        assert!(failed.output.is_empty());
        assert_eq!(failed.usage.unwrap().cost.total, 0.55);
        server._task.await.unwrap();
    }

    #[tokio::test]
    async fn radius_images_preserve_output_blocks_and_usage() {
        let server = TestHttpServer::start(vec![TestResponse::json(&json!({
            "responseId":"abc",
            "output":[{"type":"text","text":"caption"},{"type":"image","data":"QUJD","mimeType":"image/jpeg"}],
            "usage":{"input":12,"output":40,"cacheRead":6,"cost":{"total":0.39}}
        }))]).await;
        let mut model = model(&server.url);
        model.provider = "radius".into();
        model.api = "pi-image".into();
        let options = ImagesOptions {
            size: Some("1K".into()),
            session_id: Some("local-test".into()),
            ..options()
        };
        let result = generate_images_with_pi_credentials(&model, &context(), &options).await;
        assert_eq!(result.stop_reason, ImagesStopReason::Stop);
        let request = server.request(0);
        assert_eq!(request.path, "/v1/image");
        assert_eq!(
            request.body_json(),
            json!({
                "model":"image-test","context":{"input":[{"type":"text","text":"draw a cat"}]},"options":{"size":"1K","sessionId":"local-test"}
            })
        );
        assert_eq!(result.response_id.as_deref(), Some("abc"));
        assert!(
            matches!(&result.output[..],[ImagesOutputContent::Text{text},ImagesOutputContent::Image{data,..}] if text=="caption" && data=="QUJD")
        );
        let usage = result.usage.unwrap();
        assert_eq!(usage.total_tokens, 58);
        assert_eq!(usage.cost.total, 0.39);
        server._task.await.unwrap();
    }
}
