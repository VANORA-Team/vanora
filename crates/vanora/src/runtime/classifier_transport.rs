//! Shared HTTP request lifecycle for classifier adapters.

use std::{
    collections::{BTreeMap, hash_map::RandomState},
    future::Future,
    hash::{BuildHasher, Hash, Hasher},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use reqwest::{Client, Response, StatusCode, Url, header::HeaderMap};
use serde_json::Value;

use crate::runtime::classifier::{
    ClassifierApi, ClassifierSignal, identity_headers, js_order_classifier_value,
};
use crate::runtime::provider::retry::http_date_delay_ms;
use crate::runtime::{
    ClassifierModel, ClassifierOptions, ProviderHttpMethod, ProviderHttpRequest, ProviderResponse,
};

/// Keep an out-of-range Retry-After value above any configured retry limit.
pub(crate) fn retry_delay_from_seconds(seconds: f64) -> Duration {
    Duration::try_from_secs_f64(seconds.max(0.0)).unwrap_or(Duration::MAX)
}

/// Classifier payload after its per-logical-request hook has run and JSON is encoded.
#[derive(Clone, Debug)]
pub(crate) struct ClassifierPreparedPayload {
    body: Vec<u8>,
}

/// Failure from the common classifier request path. Adapters can inspect HTTP status and body
/// while keeping their own retry and provider-specific error policies.
#[derive(Clone, Debug)]
pub(crate) struct ClassifierRequestError {
    pub kind: ClassifierRequestErrorKind,
    pub message: String,
    pub response: Option<ProviderResponse>,
    pub body: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ClassifierRequestErrorKind {
    Aborted,
    Timeout,
    Hook,
    Encode,
    Header,
    Transport,
    HttpStatus,
    InvalidJson,
}

impl std::fmt::Display for ClassifierRequestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ClassifierRequestError {}

impl ClassifierRequestError {
    fn new(kind: ClassifierRequestErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            response: None,
            body: None,
        }
    }

    fn with_response(mut self, response: ProviderResponse, body: Option<String>) -> Self {
        self.response = Some(response);
        self.body = body;
        self
    }
}

/// Run a request's payload hook and encode the resulting JSON once, before an adapter's retry
/// loop. Reusing this value for every attempt preserves pi-ai's one-hook-call-per-logical-request
/// behavior.
pub(crate) async fn prepare_classifier_payload(
    model: &ClassifierModel,
    options: &ClassifierOptions,
    mut payload: Value,
) -> Result<ClassifierPreparedPayload, ClassifierRequestError> {
    if let Some(hook) = options.on_payload.as_ref() {
        match hook(&mut payload, model).await {
            Ok(Some(replacement)) => payload = replacement,
            Ok(None) => {}
            Err(error) => {
                return Err(ClassifierRequestError::new(
                    ClassifierRequestErrorKind::Hook,
                    with_anyhow_source_detail(&error),
                ));
            }
        }
    }

    // JavaScript JSON.stringify emits array-index properties numerically before the remaining
    // string properties, even when a payload hook inserted them in another order.
    let payload = js_order_classifier_value(payload);
    let body = serde_json::to_vec(&payload).map_err(|error| {
        ClassifierRequestError::new(ClassifierRequestErrorKind::Encode, error.to_string())
    })?;
    Ok(ClassifierPreparedPayload { body })
}

/// POST one prepared classifier JSON request and parse its successful response as JSON.
///
/// `payload` should be prepared once and reused across retries. This function applies a fresh
/// timeout deadline to each send and streamed-body collection, and invokes `on_response` only
/// after a successful response body has been collected and decoded as JSON.
pub(crate) async fn post_classifier_json(
    client: &Client,
    label: &str,
    url: &str,
    headers: &HeaderMap,
    model: &ClassifierModel,
    options: &ClassifierOptions,
    payload: &ClassifierPreparedPayload,
) -> Result<Value, ClassifierRequestError> {
    let timeout = options.timeout;
    let deadline = timeout.and_then(|duration| tokio::time::Instant::now().checked_add(duration));
    let wire_headers = provider_headers(headers)?;

    let metadata;
    let body;
    if let Some(transport) = options.http_transport.as_ref() {
        let request = ProviderHttpRequest {
            method: ProviderHttpMethod::Post,
            url: url.to_owned(),
            headers: wire_headers,
            body: Some(payload.body.clone()),
            timeout_ms: timeout.map(duration_millis),
        };
        let mut response =
            with_request_controls(options.signal.as_ref(), deadline, timeout, async {
                transport
                    .send(request)
                    .await
                    .map_err(|error| transport_error(error.to_string()))
            })
            .await?;
        metadata = normalize_response(response.metadata);
        let mut collected = Vec::new();
        loop {
            let next = with_request_controls(options.signal.as_ref(), deadline, timeout, async {
                response
                    .body
                    .next_chunk()
                    .await
                    .transpose()
                    .map_err(|error| transport_error(error.to_string()))
            })
            .await
            .map_err(|error| error.with_response(metadata.clone(), None))?;
            let Some(chunk) = next else {
                break;
            };
            collected.extend_from_slice(&chunk);
        }
        body = collected;
    } else {
        let request = client
            .post(url)
            .headers(headers.clone())
            .body(payload.body.clone());
        let request = if let Some(timeout) = timeout {
            request.timeout(timeout)
        } else {
            request
        };
        let response = with_request_controls(options.signal.as_ref(), deadline, timeout, async {
            request
                .send()
                .await
                .map_err(|error| request_error_from_reqwest(error, timeout))
        })
        .await?;
        metadata = response_metadata(&response);
        body = with_request_controls(options.signal.as_ref(), deadline, timeout, async {
            response
                .bytes()
                .await
                .map(|bytes| bytes.to_vec())
                .map_err(|error| request_error_from_reqwest(error, timeout))
        })
        .await
        .map_err(|error| error.with_response(metadata.clone(), None))?;
    }

    let response_text = String::from_utf8_lossy(&body).into_owned();
    if !(200..300).contains(&metadata.status) {
        return Err(ClassifierRequestError::new(
            ClassifierRequestErrorKind::HttpStatus,
            format!("{label} returned {}", metadata.status),
        )
        .with_response(metadata, Some(response_text)));
    }

    // Fetch's Response.json() decodes UTF-8 with replacement and strips a leading BOM before
    // parsing. `response_text` already has Fetch-compatible replacement decoding.
    let json_text = response_text
        .strip_prefix('\u{feff}')
        .unwrap_or(&response_text);
    let value = serde_json::from_str::<Value>(json_text).map_err(|error| {
        ClassifierRequestError::new(ClassifierRequestErrorKind::InvalidJson, error.to_string())
            .with_response(metadata.clone(), Some(response_text))
    })?;

    if let Some(hook) = options.on_response.as_ref() {
        hook(&metadata, model).await.map_err(|error| {
            ClassifierRequestError::new(
                ClassifierRequestErrorKind::Hook,
                with_anyhow_source_detail(&error),
            )
        })?;
    }

    Ok(value)
}

async fn with_request_controls<T>(
    signal: Option<&ClassifierSignal>,
    deadline: Option<tokio::time::Instant>,
    timeout: Option<Duration>,
    operation: impl Future<Output = Result<T, ClassifierRequestError>>,
) -> Result<T, ClassifierRequestError> {
    tokio::pin!(operation);
    match (signal, deadline) {
        (Some(signal), Some(deadline)) => tokio::select! {
            biased;
            _ = signal.aborted() => Err(aborted_error()),
            result = tokio::time::timeout_at(deadline, &mut operation) => {
                result.unwrap_or_else(|_| Err(timeout_error(timeout)))
            },
        },
        (Some(signal), None) => tokio::select! {
            biased;
            _ = signal.aborted() => Err(aborted_error()),
            result = &mut operation => result,
        },
        (None, Some(deadline)) => tokio::time::timeout_at(deadline, &mut operation)
            .await
            .unwrap_or_else(|_| Err(timeout_error(timeout))),
        (None, None) => operation.await,
    }
}

fn provider_headers(
    headers: &HeaderMap,
) -> Result<BTreeMap<String, String>, ClassifierRequestError> {
    headers
        .iter()
        .map(|(name, value)| {
            value
                .to_str()
                .map(|value| (name.as_str().to_owned(), value.to_owned()))
                .map_err(|error| {
                    ClassifierRequestError::new(
                        ClassifierRequestErrorKind::Header,
                        format!("invalid classifier request header {name}: {error}"),
                    )
                })
        })
        .collect()
}

fn response_metadata(response: &Response) -> ProviderResponse {
    let headers = response
        .headers()
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_ascii_lowercase(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect();
    ProviderResponse {
        status: response.status().as_u16(),
        status_text: response.status().canonical_reason().map(str::to_owned),
        headers,
    }
}

fn normalize_response(mut response: ProviderResponse) -> ProviderResponse {
    response.headers = response
        .headers
        .into_iter()
        .map(|(name, value)| (name.to_ascii_lowercase(), value))
        .collect();
    response
}

fn request_error_from_reqwest(
    error: reqwest::Error,
    timeout: Option<Duration>,
) -> ClassifierRequestError {
    if error.is_timeout()
        && let Some(timeout) = timeout
    {
        return timeout_error(Some(timeout));
    }
    transport_error(with_source_detail(&error))
}

/// Preserve the useful cause detail before the reqwest error is reduced to the public message.
/// This mirrors pi-ai's `withCauseDetail`: when no provider status/body is available, append the
/// deepest cause (up to five links) unless the outer message already contains it.
fn with_source_detail(error: &(dyn std::error::Error + 'static)) -> String {
    const MAX_CAUSE_DEPTH: usize = 5;

    let message = error.to_string();
    let mut source = error.source();
    let mut deepest = None;
    for _ in 0..MAX_CAUSE_DEPTH {
        let Some(cause) = source else {
            break;
        };
        deepest = Some(cause);
        source = cause.source();
    }

    with_deepest_source_detail(message, deepest)
}

fn with_anyhow_source_detail(error: &anyhow::Error) -> String {
    let deepest = error.chain().skip(1).take(5).last();
    with_deepest_source_detail(error.to_string(), deepest)
}

fn with_deepest_source_detail(
    message: String,
    deepest: Option<&(dyn std::error::Error + 'static)>,
) -> String {
    let Some(deepest) = deepest else {
        return message;
    };
    let detail = deepest.to_string();
    let detail = detail.trim();
    if detail.is_empty() || message.contains(detail) {
        return message;
    }
    if message.is_empty() {
        detail.to_owned()
    } else {
        format!("{message}: {detail}")
    }
}

fn duration_millis(duration: Duration) -> u64 {
    duration.as_millis().min(u64::MAX as u128) as u64
}

fn aborted_error() -> ClassifierRequestError {
    ClassifierRequestError::new(ClassifierRequestErrorKind::Aborted, "Request aborted")
}

fn timeout_error(timeout: Option<Duration>) -> ClassifierRequestError {
    ClassifierRequestError::new(
        ClassifierRequestErrorKind::Timeout,
        timeout.map_or_else(
            || "Request timed out".to_owned(),
            |timeout| format!("Request timed out after {}ms", duration_millis(timeout)),
        ),
    )
}

fn transport_error(message: String) -> ClassifierRequestError {
    ClassifierRequestError::new(ClassifierRequestErrorKind::Transport, message)
}

const MAX_ERROR_BODY_CHARS: usize = 4000;
const DEFAULT_MAX_RETRIES: u32 = 2;
const DEFAULT_MAX_RETRY_DELAY: Duration = Duration::from_secs(60);

/// Decision endpoints share bearer authentication, request hooks and backoff.
/// OpenAI's gateway timeout is specific to that API and does not suppress Radius retries.
pub(super) async fn post_decision_request(
    label: &str,
    endpoint: &Url,
    model: &ClassifierModel,
    options: &ClassifierOptions,
    payload: Value,
    has_images: bool,
) -> Result<Value, String> {
    let api_key = options
        .api_key
        .as_deref()
        .filter(|key| !key.is_empty())
        .ok_or_else(|| format!("No API key for provider: {}", model.provider))?;
    // Pi runs onPayload before constructing Fetch's request headers. Keep malformed headers
    // from preventing the hook from observing the logical request.
    let payload = prepare_classifier_payload(model, options, payload)
        .await
        .map_err(|error| error.message)?;
    let headers = request_headers(model, options, api_key, has_images)?;
    // Share the runtime's default client so repeated classifications reuse
    // warm connections instead of paying a TLS handshake each time.
    let client = crate::runtime::provider::http_client::shared_default_client()
        .map_err(|error| format!("build {label} HTTP client: {error}"))?;

    let max_retries = options.max_retries.unwrap_or(DEFAULT_MAX_RETRIES);
    let mut retry_index = 0;
    loop {
        let error = match post_classifier_json(
            &client,
            label,
            endpoint.as_str(),
            &headers,
            model,
            options,
            &payload,
        )
        .await
        {
            Ok(body) => return Ok(body),
            Err(error) if error.kind == ClassifierRequestErrorKind::HttpStatus => error,
            Err(error) if error.kind == ClassifierRequestErrorKind::Timeout => {
                let message = error.message;
                if retry_index >= max_retries {
                    return Err(message);
                }
                pause_before_retry(
                    retry_index,
                    None,
                    options.max_retry_delay,
                    &message,
                    options.signal.as_ref(),
                )
                .await?;
                retry_index += 1;
                continue;
            }
            Err(error) => return Err(error.message),
        };
        let response = error
            .response
            .ok_or_else(|| format!("{label} returned an HTTP error without response metadata"))?;
        let status = StatusCode::from_u16(response.status)
            .map_err(|error| format!("invalid {label} response status: {error}"))?;
        let retry_after = retry_after_seconds(&response.headers);
        let should_retry = response.headers.get("x-should-retry").cloned();
        let body_text = error.body.unwrap_or_default();

        if model.api == ClassifierApi::OpenAiDecisions && status == StatusCode::GATEWAY_TIMEOUT {
            return Err(format!(
                "{label} error (504): the request timed out at the gateway. Very large inputs (above roughly 600K tokens) currently exceed its time limit."
            ));
        }

        let message = format_http_error(label, status, &body_text);
        let retryable = match should_retry.as_deref() {
            Some("true") => true,
            Some("false") => false,
            _ => is_retryable(status),
        };
        if retry_index >= max_retries || !retryable {
            return Err(message);
        }
        let provider_error_message = format!("{label} returned {}", status.as_u16());
        pause_before_retry(
            retry_index,
            retry_after,
            options.max_retry_delay,
            &provider_error_message,
            options.signal.as_ref(),
        )
        .await?;
        retry_index += 1;
    }
}

pub(super) fn decision_endpoint(base_url: &str, label: &str, path: &str) -> Result<Url, String> {
    let base = base_url.trim_end_matches('/');
    let base = Url::parse(&format!("{base}/"))
        .map_err(|error| format!("invalid {label} base URL: {error}"))?;
    if base.scheme() != "http" && base.scheme() != "https" {
        return Err(format!("{label} base URL must use http or https"));
    }
    base.join(path)
        .map_err(|error| format!("invalid {label} endpoint: {error}"))
}

fn request_headers(
    model: &ClassifierModel,
    options: &ClassifierOptions,
    api_key: &str,
    has_images: bool,
) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
    let mut identity = identity_headers(model, options.identity.as_ref());
    let host = Url::parse(&model.base_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned));
    // Pi's identity helper matches these providers by URL hostname, not substring.
    if model.provider != "nvidia" && host.as_deref() != Some("integrate.api.nvidia.com") {
        identity.retain(|name, _| !name.eq_ignore_ascii_case("x-billing-invoke-origin"));
    }
    if model.provider != "opencode"
        && model.provider != "opencode-go"
        && host.as_deref() != Some("opencode.ai")
    {
        identity.retain(|name, _| !name.eq_ignore_ascii_case("x-opencode-client"));
    }
    for (name, value) in identity {
        insert_header(&mut headers, &name, &value)?;
    }
    insert_header(&mut headers, "authorization", &format!("Bearer {api_key}"))?;
    insert_header(&mut headers, "content-type", "application/json")?;
    for (name, value) in &model.headers {
        insert_header(&mut headers, name, value)?;
    }
    if model.provider == "github-copilot" && has_images {
        insert_header(&mut headers, "Copilot-Vision-Request", "true")?;
    }
    for (name, value) in &options.headers {
        if let Some(value) = value {
            insert_header(&mut headers, name, value)?;
        } else {
            remove_header(&mut headers, name)?;
        }
    }
    Ok(headers)
}

fn insert_header(headers: &mut HeaderMap, name: &str, value: &str) -> Result<(), String> {
    let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
        .map_err(|error| format!("invalid request header name: {error}"))?;
    let value = reqwest::header::HeaderValue::from_str(value)
        .map_err(|error| format!("invalid value for request header {name}: {error}"))?;
    headers.insert(name, value);
    Ok(())
}

fn remove_header(headers: &mut HeaderMap, name: &str) -> Result<(), String> {
    let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
        .map_err(|error| format!("invalid request header name: {error}"))?;
    headers.remove(name);
    Ok(())
}

fn is_retryable(status: StatusCode) -> bool {
    status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::CONFLICT
        || status == StatusCode::TOO_MANY_REQUESTS
        || status.as_u16() >= 500
}

fn retry_after_seconds(headers: &BTreeMap<String, String>) -> Option<f64> {
    if let Some(millis) = headers
        .get("retry-after-ms")
        .map(String::as_str)
        .and_then(parse_finite_f64)
    {
        return Some(millis / 1000.0);
    }
    let value = headers.get("retry-after")?;
    parse_finite_f64(value).or_else(|| http_date_delay_ms(value).map(|millis| millis / 1000.0))
}

fn parse_finite_f64(value: &str) -> Option<f64> {
    let value = value.trim_start();
    value
        .char_indices()
        .map(|(index, _)| index)
        .chain(std::iter::once(value.len()))
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .find_map(|end| {
            value[..end]
                .trim_end()
                .parse::<f64>()
                .ok()
                .filter(|value| value.is_finite())
        })
}

fn format_http_error(label: &str, status: StatusCode, body: &str) -> String {
    let status = status.as_u16();
    let body = truncate_error_body(body.trim_matches(is_javascript_trim_whitespace));
    if body.is_empty() {
        format!("{label} error ({status}): {label} returned {status}")
    } else {
        let message = format!("{label} returned {status}");
        let detail = if message.contains(&body) {
            message
        } else {
            body
        };
        format!("{label} error ({status}): {detail}")
    }
}

fn is_javascript_trim_whitespace(character: char) -> bool {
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
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
            | '\u{FEFF}'
    ) || ('\u{2000}'..='\u{200A}').contains(&character)
}

fn truncate_error_body(body: &str) -> String {
    // Pi measures this cap in JavaScript UTF-16 code units. Rust strings cannot contain an
    // isolated surrogate, so keep complete Unicode scalars while respecting the same cap.
    let total_units = body.encode_utf16().count();
    let mut prefix = String::new();
    let mut used_units = 0;
    for character in body.chars() {
        let units = character.len_utf16();
        if used_units + units > MAX_ERROR_BODY_CHARS {
            break;
        }
        prefix.push(character);
        used_units += units;
    }
    let remaining = total_units.saturating_sub(used_units);
    if remaining == 0 {
        prefix
    } else {
        format!("{prefix}... [truncated {remaining} chars]")
    }
}

async fn pause_before_retry(
    retry_index: u32,
    retry_after_seconds: Option<f64>,
    max_retry_delay: Option<Duration>,
    provider_error_message: &str,
    signal: Option<&ClassifierSignal>,
) -> Result<(), String> {
    let max_delay = max_retry_delay.unwrap_or(DEFAULT_MAX_RETRY_DELAY);
    let delay = match retry_after_seconds {
        Some(seconds) => {
            if !max_delay.is_zero() && seconds > max_delay.as_secs_f64() {
                return Err(format!(
                    "Server requested {}s retry delay (max: {}s). {provider_error_message}",
                    seconds.ceil(),
                    max_delay.as_secs_f64().ceil()
                ));
            }
            retry_delay_from_seconds(seconds)
        }
        None => {
            let seconds = 0.5_f64 * 2_f64.powi(retry_index.min(4) as i32);
            // Pi applies up to 25% downward jitter to exponential backoff.
            let mut hasher = RandomState::new().build_hasher();
            retry_index.hash(&mut hasher);
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
                .hash(&mut hasher);
            let jitter = hasher.finish() as f64 / u64::MAX as f64;
            Duration::from_secs_f64((seconds.min(8.0) * (1.0 - jitter * 0.25)).max(0.0))
        }
    };
    match signal {
        Some(signal) => tokio::select! {
            biased;
            _ = signal.aborted() => Err("Request aborted".to_owned()),
            _ = tokio::time::sleep(delay) => Ok(()),
        },
        None => {
            tokio::time::sleep(delay).await;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Arc, time::Duration};

    use reqwest::{Client, header::HeaderMap};
    use serde_json::{Value, json};

    use super::*;
    use crate::runtime::classifier::test_support::{MockResponse, MockTransport};
    use crate::runtime::classifier::{ClassifierApi, ClassifierCost, ClassifierInputModality};

    fn model() -> ClassifierModel {
        ClassifierModel {
            id: "transport-test".to_owned(),
            name: "Transport Test".to_owned(),
            api: ClassifierApi::OpenAiDecisions,
            provider: "openai".to_owned(),
            base_url: "https://transport.test/v1".to_owned(),
            input: vec![ClassifierInputModality::Text],
            context_window: 8_192,
            cost: ClassifierCost::default(),
            headers: BTreeMap::new(),
            compat: None,
        }
    }

    fn options(transport: Arc<MockTransport>) -> ClassifierOptions {
        ClassifierOptions {
            api_key: Some("test-key".to_owned()),
            http_transport: Some(transport),
            ..ClassifierOptions::default()
        }
    }

    async fn post(
        options: &ClassifierOptions,
        payload: Value,
    ) -> Result<Value, ClassifierRequestError> {
        let model = model();
        let prepared = prepare_classifier_payload(&model, options, payload).await?;
        post_classifier_json(
            &Client::new(),
            "Test API",
            "https://transport.test/v1/messages",
            &HeaderMap::new(),
            &model,
            options,
            &prepared,
        )
        .await
    }

    #[tokio::test]
    async fn timeout_and_abort_interrupt_a_stalled_response_body() {
        let transport = MockTransport::with_responses(vec![MockResponse::stalled(200)]);
        let request_options = ClassifierOptions {
            timeout: Some(Duration::from_millis(10)),
            ..options(transport.clone())
        };
        let error = post(&request_options, json!({}))
            .await
            .expect_err("stalled body times out");
        assert_eq!(error.kind, ClassifierRequestErrorKind::Timeout);
        assert_eq!(error.message, "Request timed out after 10ms");
        assert_eq!(
            error.response.expect("timeout retains metadata").status,
            200
        );

        let transport = MockTransport::with_responses(vec![MockResponse::stalled(200)]);
        let signal = crate::runtime::classifier::ClassifierSignal::new();
        signal.abort();
        let request_options = ClassifierOptions {
            signal: Some(signal),
            ..options(transport)
        };
        let error = post(&request_options, json!({}))
            .await
            .expect_err("aborted body read fails");
        assert_eq!(error.kind, ClassifierRequestErrorKind::Aborted);
        assert_eq!(error.message, "Request aborted");
    }
}
