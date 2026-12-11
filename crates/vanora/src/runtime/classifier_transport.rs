//! Shared HTTP request lifecycle for classifier adapters.

use std::{collections::BTreeMap, future::Future, time::Duration};

use reqwest::{Client, Response, header::HeaderMap};
use serde_json::Value;

use crate::runtime::classifier::{ClassifierSignal, js_order_classifier_value};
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
