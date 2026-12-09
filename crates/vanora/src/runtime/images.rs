//! OpenRouter's non-streaming image generation API over Chat Completions.
//!
//! This module is intentionally self-contained until image APIs are wired into
//! the provider registry. Its public types describe only the inputs and output
//! needed by image generation.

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
    /// Number of retries for retryable transport and HTTP errors. Defaults to zero.
    pub max_retries: Option<u32>,
    /// Maximum provider-requested retry delay. Defaults to 60 seconds; zero disables the limit.
    pub max_retry_delay: Option<Duration>,
    /// Optional target aspect ratio forwarded as `image_config.aspect_ratio`.
    pub aspect_ratio: Option<String>,
    /// Optional target resolution/size forwarded as `image_config.image_size`.
    pub size: Option<String>,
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

    if options
        .cancellation
        .as_ref()
        .is_some_and(CancellationToken::is_cancelled)
    {
        result.abort();
        return result;
    }

    if model.api != OPENROUTER_IMAGES_API {
        fail_or_abort(
            &mut result,
            options,
            format!("OpenRouter Images API requires api={OPENROUTER_IMAGES_API:?}"),
        );
        return result;
    }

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
        match crate::runtime::provider::http_client::shared_default_client() {
            Ok(client) => client,
            Err(error) => {
                fail_or_abort(
                    &mut result,
                    options,
                    format!("create OpenRouter HTTP client: {error}"),
                );
                return result;
            }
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
    let mut body = json!({
        "model": model.id,
        "messages": [{ "role": "user", "content": content }],
        "stream": false,
        "modalities": modalities,
    });
    let mut image_config = serde_json::Map::new();
    if let Some(aspect_ratio) = options
        .aspect_ratio
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        image_config.insert("aspect_ratio".to_owned(), json!(aspect_ratio));
    }
    if let Some(size) = options.size.as_deref().filter(|value| !value.is_empty()) {
        image_config.insert("image_size".to_owned(), json!(size));
    }
    if !image_config.is_empty() {
        body["image_config"] = Value::Object(image_config);
    }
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
    // Pi constructs plain default-header records with the client, but the OpenAI SDK validates
    // them while making the request, after onPayload has run. Keep malformed headers from
    // preventing the payload hook from observing the logical request.
    let headers = match request_headers(model, options) {
        Ok(headers) => headers,
        Err(error) => {
            fail_or_abort(&mut result, options, error);
            return result;
        }
    };
    let endpoint = format!("{}/chat/completions", model.base_url.trim_end_matches('/'));
    let response =
        match send_with_retry(&client, &endpoint, api_key, &headers, &body, options).await {
            Ok(response) => response,
            Err(ImageRequestError::Aborted) => {
                result.abort();
                return result;
            }
            Err(ImageRequestError::Request(error)) => {
                fail_or_abort(
                    &mut result,
                    options,
                    format!("send OpenRouter Images request: {error}"),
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

    // OpenAI SDK 7.19.0's defaultParseResponse returns null for 204 without
    // reading the body. The OpenRouter image adapter then dereferences
    // `imageResponse.id`; preserve both the response-hook order and resulting
    // null-property error.
    if status == reqwest::StatusCode::NO_CONTENT {
        if let Err(error) =
            call_response_hook(options, model, status.as_u16(), &response_headers).await
        {
            fail_or_abort(&mut result, options, error);
            return result;
        }
        fail_or_abort(
            &mut result,
            options,
            "Cannot read properties of null (reading 'id')",
        );
        return result;
    }

    if !is_json_content_type(response_headers.get("content-type")) {
        if let Err(error) =
            call_response_hook(options, model, status.as_u16(), &response_headers).await
        {
            fail_or_abort(&mut result, options, error);
            return result;
        }
        fail_or_abort(
            &mut result,
            options,
            "Cannot read properties of undefined (reading '0')",
        );
        return result;
    }

    // The SDK treats a declared zero-length JSON response, or an empty body
    // with JSON content type, as `undefined` instead of parsing it. The image
    // adapter's first access is `.id`, so report that same failure after the
    // response hook has run.
    if response_headers
        .get("content-length")
        .is_some_and(|length| length == "0")
        || response_body.is_empty()
    {
        if let Err(error) =
            call_response_hook(options, model, status.as_u16(), &response_headers).await
        {
            fail_or_abort(&mut result, options, error);
            return result;
        }
        fail_or_abort(
            &mut result,
            options,
            "Cannot read properties of undefined (reading 'id')",
        );
        return result;
    }

    // OpenAI's SDK parses JSON only when the response Content-Type is JSON. Fetch's
    // Response.text() strips an initial UTF-8 BOM before JSON.parse; reqwest's text()
    // does not, so mirror that decoding step here.
    let json_response = response_body
        .strip_prefix('\u{feff}')
        .unwrap_or(&response_body);
    let response: Value = match serde_json::from_str(json_response) {
        Ok(response) => response,
        Err(error) => {
            fail_or_abort(
                &mut result,
                options,
                format!("parse OpenRouter Images response: {error}"),
            );
            return result;
        }
    };

    if let Err(error) = call_response_hook(options, model, status.as_u16(), &response_headers).await
    {
        fail_or_abort(&mut result, options, error);
        return result;
    }

    if response.is_null() {
        fail_or_abort(
            &mut result,
            options,
            "Cannot read properties of null (reading 'id')",
        );
        return result;
    }

    result.response_id = response
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(usage) = response
        .get("usage")
        .filter(|usage| is_javascript_truthy(usage))
    {
        result.usage = Some(parse_usage(usage, &model.cost));
    }

    let Some(raw_choices) = response.get("choices") else {
        fail_or_abort(
            &mut result,
            options,
            "Cannot read properties of undefined (reading '0')",
        );
        return result;
    };
    if raw_choices.is_null() {
        fail_or_abort(
            &mut result,
            options,
            "Cannot read properties of null (reading '0')",
        );
        return result;
    }
    // Pi indexes `imageResponse.choices[0]`, so arrays, objects with a `"0"` property, and
    // strings all follow JavaScript property lookup rather than requiring an array. A missing
    // property (or a falsy first value) simply leaves the output empty.
    let first_choice = match raw_choices {
        Value::Array(choices) => choices.first(),
        Value::Object(object) => object.get("0"),
        Value::String(choices) => {
            if choices.is_empty() {
                None
            } else {
                // The first character is truthy, but a string has no `message` property.
                fail_or_abort(
                    &mut result,
                    options,
                    "Cannot read properties of undefined (reading 'content')",
                );
                return result;
            }
        }
        _ => None,
    };

    if let Some(choice) = first_choice.filter(|choice| is_javascript_truthy(choice)) {
        let Some(message) = choice.get("message") else {
            fail_or_abort(
                &mut result,
                options,
                "Cannot read properties of undefined (reading 'content')",
            );
            return result;
        };
        if message.is_null() {
            fail_or_abort(
                &mut result,
                options,
                "Cannot read properties of null (reading 'content')",
            );
            return result;
        }
        if let Some(text) = message.get("content").and_then(Value::as_str)
            && !text.is_empty()
        {
            result
                .output
                .push(ImagesOutputContent::Text { text: text.into() });
        }
        match message.get("images") {
            None | Some(Value::Null) => {}
            Some(Value::Array(images)) => {
                for image in images {
                    if image.is_null() {
                        fail_or_abort(
                            &mut result,
                            options,
                            "Cannot read properties of null (reading 'image_url')",
                        );
                        return result;
                    }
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
            // JavaScript strings are iterable in the upstream adapter; their
            // characters simply have no `image_url` property, so they add no
            // output. Other JSON primitives and objects are not iterable.
            Some(Value::String(_)) => {}
            Some(_) => {
                fail_or_abort(
                    &mut result,
                    options,
                    "choice.message.images is not iterable",
                );
                return result;
            }
        }
    }

    result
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

fn is_json_content_type(content_type: Option<&String>) -> bool {
    let Some(media_type) = content_type
        .and_then(|content_type| content_type.split(';').next())
        .map(str::trim)
    else {
        return false;
    };
    let media_type = media_type.to_ascii_lowercase();
    media_type.contains("application/json") || media_type.ends_with("+json")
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
    options: &ImagesOptions,
) -> Result<ImageHttpResponse, ImageRequestError> {
    let max_retries = options.max_retries.unwrap_or(0);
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
            api: OPENROUTER_IMAGES_API.to_owned(),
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
        assert_eq!(
            request.header("content-type"),
            Some("application/json"),
            "the SDK's JSON encoder overrides model/caller content types"
        );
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
        let mut response = TestResponse::json(&success_body("img-1"));
        response.headers.insert(
            "content-type".to_owned(),
            "application/vnd.test+json; charset=utf-8".to_owned(),
        );
        let server = TestHttpServer::start(vec![response]).await;
        let result = generate_images(&model(&server.url), &context(), &options()).await;
        assert_eq!(result.stop_reason, ImagesStopReason::Stop);
        assert_eq!(result.response_id.as_deref(), Some("img-1"));
        let usage = result.usage.expect("usage is parsed");
        assert_eq!(usage.input, 6);
        assert_eq!(usage.cache_read, 3);
        assert_eq!(usage.cache_write, 1);
        assert_eq!(usage.output, 2);
        assert_eq!(usage.total_tokens, 12);

        let server = TestHttpServer::start(vec![TestResponse::json(&json!({
            "id": 42,
            "choices": [],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        }))])
        .await;
        let result = generate_images(&model(&server.url), &context(), &options()).await;
        assert_eq!(result.stop_reason, ImagesStopReason::Stop);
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
            result.error_message.as_deref(),
            Some("500: {\"message\":\"server down\"}")
        );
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
        assert_eq!(
            result.error_message.as_deref(),
            Some("Server requested 120s retry delay (max: 1s). 429 rate limited")
        );
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn choices_follow_javascript_property_lookup() {
        let bodies = [
            json!({"id": "null-choice", "choices": [null]}),
            json!({"id": "object-choices", "choices": {}}),
            json!({"id": "indexed-object", "choices": {"0": {"message": {"content": "first"}}}}),
            json!({"id": "numeric-choices", "choices": 5}),
            json!({"id": "false-choice", "choices": [false]}),
            json!({"id": "null-choices", "choices": null}),
            json!({"id": "string-choices", "choices": "abc"}),
            json!({"id": "null-message", "choices": [{"message": null}]}),
        ];
        let server = TestHttpServer::start(bodies.iter().map(TestResponse::json).collect()).await;

        let result = generate_images(&model(&server.url), &context(), &options()).await;
        assert_eq!(result.stop_reason, ImagesStopReason::Stop);
        assert!(result.output.is_empty(), "null first choice adds no output");

        let result = generate_images(&model(&server.url), &context(), &options()).await;
        assert_eq!(result.stop_reason, ImagesStopReason::Stop);
        assert!(
            result.output.is_empty(),
            "object choices index to undefined"
        );

        let result = generate_images(&model(&server.url), &context(), &options()).await;
        assert_eq!(result.stop_reason, ImagesStopReason::Stop);
        assert_eq!(
            result.output,
            vec![ImagesOutputContent::Text {
                text: "first".to_owned()
            }]
        );

        let result = generate_images(&model(&server.url), &context(), &options()).await;
        assert_eq!(result.stop_reason, ImagesStopReason::Stop);
        assert!(
            result.output.is_empty(),
            "number property lookup is undefined"
        );

        let result = generate_images(&model(&server.url), &context(), &options()).await;
        assert_eq!(result.stop_reason, ImagesStopReason::Stop);
        assert!(
            result.output.is_empty(),
            "falsy first choice adds no output"
        );

        let result = generate_images(&model(&server.url), &context(), &options()).await;
        assert_eq!(result.stop_reason, ImagesStopReason::Error);
        assert_eq!(
            result.error_message.as_deref(),
            Some("Cannot read properties of null (reading '0')")
        );

        let result = generate_images(&model(&server.url), &context(), &options()).await;
        assert_eq!(result.stop_reason, ImagesStopReason::Error);
        assert_eq!(
            result.error_message.as_deref(),
            Some("Cannot read properties of undefined (reading 'content')")
        );

        let result = generate_images(&model(&server.url), &context(), &options()).await;
        assert_eq!(result.stop_reason, ImagesStopReason::Error);
        assert_eq!(
            result.error_message.as_deref(),
            Some("Cannot read properties of null (reading 'content')")
        );
        assert_eq!(server.requests().len(), bodies.len());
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
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        let body: Value = serde_json::from_slice(&requests[0].body).expect("json body");
        assert_eq!(
            body["image_config"],
            json!({"aspect_ratio": "16:9", "image_size": "2K"})
        );
    }
}
