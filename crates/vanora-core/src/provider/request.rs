//! Shared request options and injectable HTTP transport for provider APIs.
//!
//! The field names and serialized spellings follow pi-ai's shared stream
//! options where practical. Request options are deliberately not serializable:
//! they can contain secrets, live cancellation signals, transports, and hooks.

use std::{
    collections::BTreeMap,
    fmt,
    future::Future,
    pin::Pin,
    sync::Arc,
};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::CancellationToken;

/// A provider credential whose debug representation never reveals its value.
#[derive(Clone, Default)]
pub struct SecretString(String);

impl SecretString {
    /// Wrap a credential.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Borrow the credential for request authentication.
    pub fn expose_secret(&self) -> &str {
        &self.0
    }

    /// Consume the wrapper and return the credential.
    pub fn into_inner(self) -> String {
        self.0
    }
}

impl From<String> for SecretString {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for SecretString {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("[REDACTED]")
    }
}

/// Provider-scoped environment overrides. Explicit values take precedence
/// over ambient process environment values when resolving provider settings.
pub type ProviderEnv = BTreeMap<String, String>;

/// Header overrides applied after provider and model defaults. A None value
/// removes a default header with the same name.
pub type ProviderHeaders = BTreeMap<String, Option<String>>;

/// User-Agent policy used by ClientIdentity.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(untagged)]
pub enum UserAgentMode {
    /// Send a detailed product, version, platform, runtime, and architecture value.
    Standard(StandardUserAgent),
    /// Send a caller-supplied User-Agent value.
    Custom { custom: String },
}

/// Built-in User-Agent formats.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StandardUserAgent {
    /// Send a short product name.
    Short,
    /// Send a detailed product and runtime string.
    Detailed,
}

/// Provider attribution sent through provider-specific headers.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientAttribution {
    /// Application or client name.
    pub name: String,
    /// Application URL.
    pub url: String,
    /// Optional application categories.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub categories: Option<Vec<String>>,
}

/// How a client identifies itself to provider endpoints.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientIdentity {
    /// User-Agent policy. Unset means a detailed default identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<UserAgentMode>,
    /// Provider attribution. Unset means no attribution headers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<ClientAttribution>,
    /// Product version used by the detailed User-Agent format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// Provider-neutral sampling parameters understood by an adapter.
pub type SamplingParams = BTreeMap<String, Value>;

/// Provider-neutral tool selection.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolChoice {
    /// Let the provider decide whether to call a tool.
    Auto,
    /// Do not call tools for this request.
    None,
}

/// Provider-neutral reasoning effort.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingLevel {
    /// Minimum supported reasoning effort.
    Minimal,
    /// Low reasoning effort.
    Low,
    /// Medium reasoning effort.
    Medium,
    /// High reasoning effort.
    High,
    /// Extra-high reasoning effort.
    Xhigh,
    /// Maximum reasoning effort.
    Max,
}

/// Token budgets requested for reasoning levels on providers that accept them.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingBudgets {
    /// Budget for minimal reasoning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimal: Option<u32>,
    /// Budget for low reasoning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub low: Option<u32>,
    /// Budget for medium reasoning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub medium: Option<u32>,
    /// Budget for high reasoning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub high: Option<u32>,
}

/// Prompt-cache retention requested by the caller.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheRetention {
    /// Do not request prompt caching.
    None,
    /// Request short-lived prompt caching.
    Short,
    /// Request long-lived prompt caching.
    Long,
}

/// Preferred provider transport for APIs supporting multiple transports.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PreferredTransport {
    /// Server-sent events over HTTP.
    Sse,
    /// A WebSocket connection.
    Websocket,
    /// A WebSocket connection that may be reused from a cache.
    WebsocketCached,
    /// Let the adapter choose.
    Auto,
}

/// Deferred execution policy accepted by providers with durable response handles.
/// Its serde representation mirrors pi-ai: a boolean or an object with a window.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(untagged)]
pub enum DeferredOptions {
    /// Enable or disable deferred execution with the provider's default window.
    Enabled(bool),
    /// Enable deferred execution for an explicit provider-supported window.
    Window { window: DeferredWindow },
}

/// Provider-supported lifetime of a deferred response window.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum DeferredWindow {
    /// Fifteen minutes.
    #[serde(rename = "15m")]
    Minutes15,
    /// One hour.
    #[serde(rename = "1h")]
    Hour1,
    /// One day.
    #[serde(rename = "24h")]
    Hours24,
}

/// Identity of the provider request, supplied to hooks without exposing credentials.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderCallContext {
    /// Provider registry ID.
    pub provider: String,
    /// Provider-native API ID.
    pub api: String,
    /// Model ID selected for this request.
    pub model: String,
}

/// HTTP response metadata passed to response hooks.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderResponse {
    /// HTTP status code.
    pub status: u16,
    /// Response headers, normalized by the transport.
    pub headers: BTreeMap<String, String>,
}

/// A future returned by an asynchronous request hook.
pub type ProviderHookFuture<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

/// Async hook that can inspect or mutate a provider payload before encoding.
pub type OnPayloadHook =
    Arc<dyn for<'a> Fn(&'a mut Value, &'a ProviderCallContext) -> ProviderHookFuture<'a> + Send + Sync>;

/// Async hook called after response headers arrive and before body consumption.
pub type OnResponseHook = Arc<
    dyn for<'a> Fn(&'a ProviderResponse, &'a ProviderCallContext) -> ProviderHookFuture<'a>
        + Send
        + Sync,
>;

/// Async observer for an adapter-parsed event before shared normalization.
pub type OnProviderStreamEventHook = Arc<
    dyn for<'a> Fn(&'a Value, &'a ProviderCallContext) -> ProviderHookFuture<'a> + Send + Sync,
>;

/// HTTP method accepted by an injected provider transport.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderHttpMethod {
    /// Read a resource.
    Get,
    /// Submit a request.
    Post,
    /// Replace a resource.
    Put,
    /// Delete a resource.
    Delete,
}

/// One provider HTTP request handed to an injected ProviderTransport.
#[derive(Clone, Debug)]
pub struct ProviderHttpRequest {
    /// HTTP method.
    pub method: ProviderHttpMethod,
    /// Fully resolved endpoint URL.
    pub url: String,
    /// Headers after provider, model, identity, and caller overrides are merged.
    pub headers: BTreeMap<String, String>,
    /// Serialized request payload, if any.
    pub body: Option<Vec<u8>>,
    /// Request timeout in milliseconds.
    pub timeout_ms: Option<u64>,
}

/// Error emitted while an injected transport sends or streams a response.
#[derive(Clone, Debug, thiserror::Error)]
#[error("provider transport error: {0}")]
pub struct ProviderTransportError(pub String);

/// Sender half for producing a streamed HTTP response body.
pub type ProviderBodySender = mpsc::Sender<std::result::Result<Vec<u8>, ProviderTransportError>>;

/// Incremental response body returned by an injected transport.
#[derive(Debug)]
pub struct ProviderResponseBody {
    chunks: mpsc::Receiver<std::result::Result<Vec<u8>, ProviderTransportError>>,
}

impl ProviderResponseBody {
    /// Create a streamed body and its producer. Capacity is clamped to at least one.
    pub fn channel(capacity: usize) -> (ProviderBodySender, Self) {
        let (sender, chunks) = mpsc::channel(capacity.max(1));
        (sender, Self { chunks })
    }

    /// Receive the next body chunk, or None after the stream ends.
    pub async fn next_chunk(
        &mut self,
    ) -> Option<std::result::Result<Vec<u8>, ProviderTransportError>> {
        self.chunks.recv().await
    }
}

/// HTTP response returned by an injected provider transport.
#[derive(Debug)]
pub struct ProviderHttpResponse {
    /// Status and headers, also supplied to on_response.
    pub metadata: ProviderResponse,
    /// Incremental response body; adapters consume chunks as they arrive.
    pub body: ProviderResponseBody,
}

/// Async provider HTTP transport, injectable in place of the built-in reqwest client.
pub trait ProviderTransport: Send + Sync {
    /// Send a request and return response metadata with an incremental body stream.
    fn send<'a>(
        &'a self,
        request: ProviderHttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<ProviderHttpResponse>> + Send + 'a>>;
}

/// Shared request and stream options for native provider adapters.
///
/// Field names follow pi-ai's StreamOptions intent. This options object is not
/// serializable because it may contain credentials, callbacks, and live handles.
#[derive(Clone, Default)]
pub struct ProviderRequestOptions {
    /// Cooperative cancellation signal for this in-flight request.
    pub signal: Option<CancellationToken>,
    /// Per-request credential override. Its debug output is always redacted.
    pub api_key: Option<SecretString>,
    /// Provider-scoped environment values taking precedence over process values.
    pub env: Option<ProviderEnv>,
    /// Request headers. None removes provider or model defaults with that name.
    pub headers: Option<ProviderHeaders>,
    /// Calling client identity for User-Agent and provider attribution headers.
    pub identity: Option<ClientIdentity>,
    /// HTTP timeout in milliseconds.
    pub timeout_ms: Option<u64>,
    /// Maximum retry attempts for adapters that support automatic retries.
    pub max_retries: Option<u32>,
    /// Maximum server-requested retry delay in milliseconds; zero disables the cap.
    pub max_retry_delay_ms: Option<u64>,
    /// WebSocket handshake timeout in milliseconds.
    pub websocket_connect_timeout_ms: Option<u64>,
    /// Optional caller-provided HTTP transport. WebSocket-only APIs may reject it.
    pub http_transport: Option<Arc<dyn ProviderTransport>>,
    /// Hook invoked with the provider JSON payload before encoding and sending.
    pub on_payload: Option<OnPayloadHook>,
    /// Hook invoked after response metadata arrives and before body consumption.
    pub on_response: Option<OnResponseHook>,
    /// Observer for each parsed provider event before normalization.
    pub on_provider_stream_event: Option<OnProviderStreamEventHook>,
    /// Explicit sampling temperature.
    pub temperature: Option<f64>,
    /// Maximum output tokens requested from the provider.
    pub max_tokens: Option<u32>,
    /// Arbitrary sampling fields applied by adapters that support them.
    pub sampling_params: Option<SamplingParams>,
    /// Preferred transport for providers supporting multiple transports.
    pub transport: Option<PreferredTransport>,
    /// Provider-neutral tool selection.
    pub tool_choice: Option<ToolChoice>,
    /// Provider-neutral reasoning effort.
    pub reasoning: Option<ThinkingLevel>,
    /// Custom token budgets for token-based reasoning APIs.
    pub thinking_budgets: Option<ThinkingBudgets>,
    /// Requested prompt-cache retention.
    pub cache_retention: Option<CacheRetention>,
    /// Stable conversation identifier for provider-side cache or routing support.
    pub session_id: Option<String>,
    /// Avoid creating or updating provider-side continuation state for this call.
    pub disable_continuation: Option<bool>,
    /// Ask a capable provider to return a durable deferred response handle.
    pub deferred: Option<DeferredOptions>,
    /// Provider-specific metadata understood by some APIs.
    pub metadata: Option<BTreeMap<String, Value>>,
}

impl fmt::Debug for ProviderRequestOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderRequestOptions")
            .field("signal", &self.signal)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("env", &self.env.as_ref().map(|_| "[REDACTED]"))
            .field("headers", &self.headers.as_ref().map(|_| "[configured]"))
            .field("identity", &self.identity)
            .field("timeout_ms", &self.timeout_ms)
            .field("max_retries", &self.max_retries)
            .field("max_retry_delay_ms", &self.max_retry_delay_ms)
            .field("websocket_connect_timeout_ms", &self.websocket_connect_timeout_ms)
            .field("http_transport", &self.http_transport.as_ref().map(|_| "[configured]"))
            .field("on_payload", &self.on_payload.as_ref().map(|_| "[configured]"))
            .field("on_response", &self.on_response.as_ref().map(|_| "[configured]"))
            .field(
                "on_provider_stream_event",
                &self.on_provider_stream_event.as_ref().map(|_| "[configured]"),
            )
            .field("temperature", &self.temperature)
            .field("max_tokens", &self.max_tokens)
            .field("sampling_params", &self.sampling_params)
            .field("transport", &self.transport)
            .field("tool_choice", &self.tool_choice)
            .field("reasoning", &self.reasoning)
            .field("thinking_budgets", &self.thinking_budgets)
            .field("cache_retention", &self.cache_retention)
            .field("session_id", &self.session_id)
            .field("disable_continuation", &self.disable_continuation)
            .field("deferred", &self.deferred)
            .field("metadata", &self.metadata)
            .finish()
    }
}

/// Stream options share this request contract until adapters expose separate
/// deferred/simple call entry points.
pub type StreamOptions = ProviderRequestOptions;

/// Simple stream options include provider-neutral tool, reasoning, and deferred
/// controls already present on ProviderRequestOptions.
pub type SimpleStreamOptions = ProviderRequestOptions;

/// Options for fetching a deferred response. wait_ms is the maximum provider-side
/// long-poll duration; zero requests a single status check.
#[derive(Clone, Debug, Default)]
pub struct DeferredFetchOptions {
    /// Base authentication, transport, cancellation, and callback options.
    pub request: ProviderRequestOptions,
    /// Maximum provider long-poll duration in milliseconds.
    pub wait_ms: Option<u64>,
}
