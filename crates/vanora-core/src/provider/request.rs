//! Shared request options and injectable HTTP transport for provider APIs.
//!
//! The field names and serialized spellings follow pi-ai's shared stream
//! options where practical. Request options are deliberately not serializable:
//! they can contain secrets, live cancellation signals, transports, and hooks.

use std::{collections::BTreeMap, fmt, future::Future, pin::Pin, sync::Arc};

use anyhow::Result;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::{CancellationToken, ModelSpeed};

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

/// Attribution Vanora sends while install telemetry is enabled.
pub fn vanora_client_attribution() -> ClientAttribution {
    ClientAttribution {
        name: "vanora".to_owned(),
        url: "https://github.com/vanora".to_owned(),
        categories: Some(vec!["cli-agent".to_owned()]),
    }
}

/// Add or remove Vanora's install-telemetry attribution on `identity`.
///
/// Enabling attributes a client that carries no attribution. Disabling removes
/// only Vanora's own attribution, so a caller-supplied one stays in place.
pub fn apply_install_telemetry_attribution(identity: &mut Option<ClientIdentity>, enabled: bool) {
    if enabled {
        identity
            .get_or_insert_with(ClientIdentity::default)
            .attribution
            .get_or_insert_with(vanora_client_attribution);
        return;
    }
    let Some(identity) = identity.as_mut() else {
        return;
    };
    if identity.attribution == Some(vanora_client_attribution()) {
        identity.attribution = None;
    }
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
///
/// The variants mirror Pi's OpenAI-compatible `tool_choice` values, including
/// forcing one named function. Adapters may reject variants they do not support.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ToolChoice {
    /// Let the provider decide whether to call a tool.
    Auto,
    /// Do not call tools for this request.
    None,
    /// Require the provider to call some tool.
    Required,
    /// Require any tool, the spelling Mistral uses for the same constraint.
    /// Adapters without a distinct spelling treat it like `Required`.
    Any,
    /// Require the provider to call this named function.
    Function { name: String },
}

impl Serialize for ToolChoice {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Auto => serializer.serialize_str("auto"),
            Self::None => serializer.serialize_str("none"),
            Self::Required => serializer.serialize_str("required"),
            Self::Any => serializer.serialize_str("any"),
            Self::Function { name } => {
                use serde::ser::SerializeStruct;
                let mut choice = serializer.serialize_struct("ToolChoice", 2)?;
                choice.serialize_field("type", "function")?;
                choice.serialize_field("name", name)?;
                choice.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for ToolChoice {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        use serde::de::Error as _;
        match Value::deserialize(deserializer)? {
            Value::String(value) => match value.as_str() {
                "auto" => Ok(Self::Auto),
                "none" => Ok(Self::None),
                "required" => Ok(Self::Required),
                "any" => Ok(Self::Any),
                _ => Err(D::Error::custom(format!("unknown tool choice {value:?}"))),
            },
            Value::Object(object)
                if object.get("type").and_then(Value::as_str) == Some("function") =>
            {
                let name = object.get("name").and_then(Value::as_str).ok_or_else(|| {
                    D::Error::custom("function tool choice requires a string name")
                })?;
                Ok(Self::Function {
                    name: name.to_owned(),
                })
            }
            _ => Err(D::Error::custom(
                "tool choice must be auto, none, required, or a function choice",
            )),
        }
    }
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

/// Native `prompt_mode` setting accepted by Mistral Conversations.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MistralPromptMode {
    /// Enable Mistral's reasoning prompt mode.
    Reasoning,
}

/// Native `reasoning_effort` setting accepted by Mistral Conversations.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MistralReasoningEffort {
    /// Disable model reasoning.
    None,
    /// Low reasoning effort.
    Low,
    /// Medium reasoning effort.
    Medium,
    /// High reasoning effort.
    High,
    /// Maximum reasoning effort.
    Max,
}

/// Thinking levels accepted by Google's Gemini generation API.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum GoogleThinkingLevel {
    /// Let the model choose its thinking level.
    ThinkingLevelUnspecified,
    /// Minimum Gemini 3 thinking effort.
    Minimal,
    /// Low Gemini 3 thinking effort.
    Low,
    /// Medium Gemini 3 thinking effort.
    Medium,
    /// High Gemini 3 thinking effort.
    High,
}

/// Google-specific thinking controls corresponding to Pi's Google adapter options.
///
/// `budget_tokens` is used for token-budget models such as Gemini 2.5. `level`
/// is used for level-based models such as Gemini 3. When both are provided,
/// `level` takes precedence, matching Pi's Google request construction.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleThinkingOptions {
    /// Whether to enable model thinking. An explicit `false` asks Google to
    /// apply the adapter's provider-specific disabled-thinking configuration.
    pub enabled: bool,
    /// Explicit Google thinking token budget (`-1` for dynamic, `0` to disable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_tokens: Option<i64>,
    /// Explicit Gemini 3 thinking level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<GoogleThinkingLevel>,
}

/// How Anthropic Messages and Bedrock return Claude thinking content.
/// Serde accepts the wire values `"summarized"` and `"omitted"`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BedrockThinkingDisplay {
    /// Return summarized thinking text.
    Summarized,
    /// Return an empty thinking field while preserving its signature for continuity.
    Omitted,
}

/// Anthropic Messages spelling of the shared Claude thinking display option.
pub type AnthropicThinkingDisplay = BedrockThinkingDisplay;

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

impl PreferredTransport {
    /// The spelling used by Pi's `transport` setting.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sse => "sse",
            Self::Websocket => "websocket",
            Self::WebsocketCached => "websocket-cached",
            Self::Auto => "auto",
        }
    }

    /// Parse a Pi `transport` setting value.
    pub fn parse_setting(value: &str) -> Option<Self> {
        match value {
            "sse" => Some(Self::Sse),
            "websocket" => Some(Self::Websocket),
            "websocket-cached" => Some(Self::WebsocketCached),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }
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
    /// HTTP status message when exposed by the transport. Reqwest can provide the standard
    /// reason phrase; injected transports can preserve a custom `Response.statusText`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_text: Option<String>,
    /// Response headers, normalized by the transport.
    pub headers: BTreeMap<String, String>,
}

/// A future returned by an asynchronous request hook.
pub type ProviderHookFuture<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

/// A future returned by the asynchronous provider payload hook.
pub type OnPayloadHookFuture<'a> = Pin<Box<dyn Future<Output = Result<Option<Value>>> + Send + 'a>>;

/// Async hook that can inspect, mutate, or replace a provider payload before encoding.
///
/// Returning `None` keeps the payload as currently mutated. Returning `Some(value)` replaces it;
/// `Some(Value::Null)` is therefore distinct from keeping the payload unchanged.
pub type OnPayloadHook = Arc<
    dyn for<'a> Fn(&'a mut Value, &'a ProviderCallContext) -> OnPayloadHookFuture<'a> + Send + Sync,
>;

/// Apply an optional provider payload hook, including a returned replacement value.
pub(crate) async fn apply_on_payload_hook(
    hook: Option<&OnPayloadHook>,
    payload: &mut Value,
    context: &ProviderCallContext,
) -> Result<()> {
    if let Some(hook) = hook
        && let Some(replacement) = hook(payload, context).await?
    {
        *payload = replacement;
    }
    Ok(())
}

/// Async hook called after response headers arrive and before body consumption.
pub type OnResponseHook = Arc<
    dyn for<'a> Fn(&'a ProviderResponse, &'a ProviderCallContext) -> ProviderHookFuture<'a>
        + Send
        + Sync,
>;

/// Async observer for an adapter-parsed event before shared normalization.
pub type OnProviderStreamEventHook =
    Arc<dyn for<'a> Fn(&'a Value, &'a ProviderCallContext) -> ProviderHookFuture<'a> + Send + Sync>;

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
#[derive(Clone, Debug)]
pub struct ProviderTransportError(pub String);

impl fmt::Display for ProviderTransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "provider transport error: {}", self.0)
    }
}

impl std::error::Error for ProviderTransportError {}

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
    /// Status, status text, and headers, also supplied to on_response.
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

/// One mid-conversation instruction or tool-loadout update.
///
/// The fields mirror pi-ai's later `SystemMessage` entries: `text` and
/// `sections` carry instruction changes, `tools_added` and `tools_removed` carry a
/// tool-loadout change at the same point in the conversation.
#[derive(Clone, Debug, Default)]
pub struct MidConvoUpdate {
    /// Instruction text introduced at this point.
    pub text: String,
    /// Named prompt sections: `Some` replaces or adds, `None` removes.
    pub sections: BTreeMap<String, Option<String>>,
    /// Complete tool definitions that become available at this point.
    pub tools_added: Vec<Value>,
    /// Names of tools that stop being available at this point.
    pub tools_removed: Vec<String>,
}

/// Native compaction modes for OpenAI Responses requests.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResponsesCompactionMode {
    /// Let the server compact during generation when context crosses the threshold.
    Inline { threshold: u64 },
    /// Request only a compaction checkpoint.
    Explicit,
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
    /// Bedrock bearer-token override. Its debug output is always redacted.
    pub bearer_token: Option<SecretString>,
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
    /// Mid-conversation instruction or tool-loadout updates, in transcript order.
    /// Adapters that cannot express them inline fold them into the leading prompt.
    pub mid_convo: Option<Vec<MidConvoUpdate>>,
    /// Responses-native context compaction for this request.
    pub responses_compaction: Option<ResponsesCompactionMode>,
    /// Provider-neutral reasoning effort.
    pub reasoning: Option<ThinkingLevel>,
    /// Mistral-native prompt mode. Overrides the mode inferred from `reasoning`.
    pub mistral_prompt_mode: Option<MistralPromptMode>,
    /// Mistral-native reasoning effort, including an explicit `none` value.
    /// Overrides the effort inferred from `reasoning`.
    pub mistral_reasoning_effort: Option<MistralReasoningEffort>,
    /// Google-specific enabled/budget/level thinking controls.
    pub google_thinking: Option<GoogleThinkingOptions>,
    /// Custom token budgets for token-based reasoning APIs.
    pub thinking_budgets: Option<ThinkingBudgets>,
    /// Requested prompt-cache retention.
    pub cache_retention: Option<CacheRetention>,
    /// Stable conversation identifier for provider-side cache or routing support.
    pub session_id: Option<String>,
    /// Ask the Pi Messages backend to include debug response metadata.
    pub debug: Option<bool>,
    /// Avoid creating or updating provider-side continuation state for this call.
    pub disable_continuation: Option<bool>,
    /// Ask a capable provider to return a durable deferred response handle.
    pub deferred: Option<DeferredOptions>,
    /// Provider-specific metadata understood by some APIs.
    pub metadata: Option<BTreeMap<String, Value>>,
    /// Bedrock Converse request metadata used for cost allocation tagging.
    pub request_metadata: Option<BTreeMap<String, String>>,
    /// Google Cloud project override for Vertex AI requests.
    pub project: Option<String>,
    /// Google Cloud location override for Vertex AI requests.
    pub location: Option<String>,
    /// Bedrock AWS region override.
    pub region: Option<String>,
    /// Bedrock AWS shared-credentials profile override.
    pub profile: Option<String>,
    /// Azure OpenAI API version override. Wins over `AZURE_OPENAI_API_VERSION`;
    /// the environment value still applies when this is absent.
    pub azure_api_version: Option<String>,
    /// Azure OpenAI resource name override used to build the default
    /// `https://{resource}.openai.azure.com/openai/v1` base URL. Wins over
    /// `AZURE_OPENAI_RESOURCE_NAME`.
    pub azure_resource_name: Option<String>,
    /// Azure OpenAI base URL override. Wins over `AZURE_OPENAI_BASE_URL`; the
    /// environment value still applies when this is absent.
    pub azure_base_url: Option<String>,
    /// Azure OpenAI deployment name override. Wins over
    /// `AZURE_OPENAI_DEPLOYMENT_NAME_MAP`.
    pub azure_deployment_name: Option<String>,
    /// Claude thinking-block display mode for Anthropic Messages and Bedrock.
    /// When reasoning is enabled, defaults to `summarized`; `omitted` returns
    /// an empty thinking field while retaining the signature for continuity.
    pub thinking_display: Option<AnthropicThinkingDisplay>,
    /// Whether to request Anthropic's interleaved-thinking beta or enable it in
    /// Bedrock's token-budget configuration. Defaults to true; adaptive models
    /// have the capability built in and do not need the beta/config flag.
    pub interleaved_thinking: Option<bool>,
    /// OpenAI service tier, where supported by the selected API.
    pub service_tier: Option<String>,
    /// Serving speed selected with the current model. Applies to Codex requests.
    pub model_speed: Option<ModelSpeed>,
    /// Provider reasoning summary mode, where supported.
    pub reasoning_summary: Option<String>,
    /// OpenAI Codex text verbosity, where supported.
    pub text_verbosity: Option<String>,
}

impl fmt::Debug for ProviderRequestOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderRequestOptions")
            .field("signal", &self.signal)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("env", &self.env.as_ref().map(|_| "[REDACTED]"))
            .field("headers", &self.headers.as_ref().map(|_| "[configured]"))
            .field("identity", &self.identity)
            .field("timeout_ms", &self.timeout_ms)
            .field("max_retries", &self.max_retries)
            .field("max_retry_delay_ms", &self.max_retry_delay_ms)
            .field(
                "websocket_connect_timeout_ms",
                &self.websocket_connect_timeout_ms,
            )
            .field(
                "http_transport",
                &self.http_transport.as_ref().map(|_| "[configured]"),
            )
            .field(
                "on_payload",
                &self.on_payload.as_ref().map(|_| "[configured]"),
            )
            .field(
                "on_response",
                &self.on_response.as_ref().map(|_| "[configured]"),
            )
            .field(
                "on_provider_stream_event",
                &self
                    .on_provider_stream_event
                    .as_ref()
                    .map(|_| "[configured]"),
            )
            .field("temperature", &self.temperature)
            .field("max_tokens", &self.max_tokens)
            .field("sampling_params", &self.sampling_params)
            .field("transport", &self.transport)
            .field("tool_choice", &self.tool_choice)
            .field("mid_convo", &self.mid_convo)
            .field("responses_compaction", &self.responses_compaction)
            .field("reasoning", &self.reasoning)
            .field("mistral_prompt_mode", &self.mistral_prompt_mode)
            .field("mistral_reasoning_effort", &self.mistral_reasoning_effort)
            .field("google_thinking", &self.google_thinking)
            .field("thinking_budgets", &self.thinking_budgets)
            .field("cache_retention", &self.cache_retention)
            .field("session_id", &self.session_id)
            .field("debug", &self.debug)
            .field("disable_continuation", &self.disable_continuation)
            .field("deferred", &self.deferred)
            .field("metadata", &self.metadata.as_ref().map(|_| "[REDACTED]"))
            .field(
                "request_metadata",
                &self.request_metadata.as_ref().map(|_| "[REDACTED]"),
            )
            .field("project", &self.project)
            .field("location", &self.location)
            .field("region", &self.region)
            .field("profile", &self.profile)
            .field("azure_api_version", &self.azure_api_version)
            .field("azure_resource_name", &self.azure_resource_name)
            .field("azure_base_url", &self.azure_base_url)
            .field("azure_deployment_name", &self.azure_deployment_name)
            .field("thinking_display", &self.thinking_display)
            .field("interleaved_thinking", &self.interleaved_thinking)
            .field("service_tier", &self.service_tier)
            .field("model_speed", &self.model_speed)
            .field("reasoning_summary", &self.reasoning_summary)
            .field("text_verbosity", &self.text_verbosity)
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

impl ProviderRequestOptions {
    /// Names of options set to meaningful non-default values. This allows each
    /// adapter to fail clearly for fields it does not yet implement.
    pub(crate) fn non_default_option_names(&self) -> Vec<&'static str> {
        let mut names = Vec::new();
        if self.signal.is_some() {
            names.push("signal");
        }
        if self.api_key.is_some() {
            names.push("api_key");
        }
        if self
            .bearer_token
            .as_ref()
            .is_some_and(|token| !token.expose_secret().is_empty())
        {
            names.push("bearer_token");
        }
        if self.env.as_ref().is_some_and(|values| !values.is_empty()) {
            names.push("env");
        }
        if self
            .headers
            .as_ref()
            .is_some_and(|values| !values.is_empty())
        {
            names.push("headers");
        }
        if self.identity.as_ref().is_some_and(|identity| {
            identity.user_agent.is_some()
                || identity.attribution.is_some()
                || identity.version.is_some()
        }) {
            names.push("identity");
        }
        if self.timeout_ms.is_some() {
            names.push("timeout_ms");
        }
        if self.max_retries.is_some() {
            names.push("max_retries");
        }
        if self.max_retry_delay_ms.is_some() {
            names.push("max_retry_delay_ms");
        }
        if self.websocket_connect_timeout_ms.is_some() {
            names.push("websocket_connect_timeout_ms");
        }
        if self.http_transport.is_some() {
            names.push("http_transport");
        }
        if self.on_payload.is_some() {
            names.push("on_payload");
        }
        if self.on_response.is_some() {
            names.push("on_response");
        }
        if self.on_provider_stream_event.is_some() {
            names.push("on_provider_stream_event");
        }
        if self.temperature.is_some() {
            names.push("temperature");
        }
        if self.max_tokens.is_some() {
            names.push("max_tokens");
        }
        if self
            .sampling_params
            .as_ref()
            .is_some_and(|values| !values.is_empty())
        {
            names.push("sampling_params");
        }
        if self.transport.is_some() {
            names.push("transport");
        }
        if self.tool_choice.is_some() {
            names.push("tool_choice");
        }
        if self
            .mid_convo
            .as_ref()
            .is_some_and(|updates| !updates.is_empty())
        {
            names.push("mid_convo");
        }
        if self.reasoning.is_some() {
            names.push("reasoning");
        }
        if self.mistral_prompt_mode.is_some() {
            names.push("mistral_prompt_mode");
        }
        if self.mistral_reasoning_effort.is_some() {
            names.push("mistral_reasoning_effort");
        }
        if self.google_thinking.is_some() {
            names.push("google_thinking");
        }
        if self.thinking_budgets.as_ref().is_some_and(|budgets| {
            budgets.minimal.is_some()
                || budgets.low.is_some()
                || budgets.medium.is_some()
                || budgets.high.is_some()
        }) {
            names.push("thinking_budgets");
        }
        if self.cache_retention.is_some() {
            names.push("cache_retention");
        }
        if self.session_id.is_some() {
            names.push("session_id");
        }
        if self.debug == Some(true) {
            names.push("debug");
        }
        if self.disable_continuation == Some(true) {
            names.push("disable_continuation");
        }
        if self
            .deferred
            .as_ref()
            .is_some_and(|deferred| !matches!(deferred, DeferredOptions::Enabled(false)))
        {
            names.push("deferred");
        }
        if self
            .metadata
            .as_ref()
            .is_some_and(|values| !values.is_empty())
        {
            names.push("metadata");
        }
        if self
            .request_metadata
            .as_ref()
            .is_some_and(|values| !values.is_empty())
        {
            names.push("request_metadata");
        }
        if self
            .project
            .as_deref()
            .is_some_and(|value| !value.is_empty())
        {
            names.push("project");
        }
        if self
            .location
            .as_deref()
            .is_some_and(|value| !value.is_empty())
        {
            names.push("location");
        }
        if self
            .region
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
        {
            names.push("region");
        }
        if self
            .profile
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
        {
            names.push("profile");
        }
        if self
            .azure_api_version
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
        {
            names.push("azure_api_version");
        }
        if self
            .azure_resource_name
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
        {
            names.push("azure_resource_name");
        }
        if self
            .azure_base_url
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
        {
            names.push("azure_base_url");
        }
        if self
            .azure_deployment_name
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
        {
            names.push("azure_deployment_name");
        }
        if self.thinking_display.is_some() {
            names.push("thinking_display");
        }
        if self.interleaved_thinking.is_some() {
            names.push("interleaved_thinking");
        }
        if self
            .service_tier
            .as_deref()
            .is_some_and(|value| !value.is_empty())
        {
            names.push("service_tier");
        }
        if self
            .reasoning_summary
            .as_deref()
            .is_some_and(|value| !value.is_empty())
        {
            names.push("reasoning_summary");
        }
        if self
            .text_verbosity
            .as_deref()
            .is_some_and(|value| !value.is_empty())
        {
            names.push("text_verbosity");
        }
        names
    }
}
