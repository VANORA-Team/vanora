//! Public types and provider contract for structured classifier models.

use std::{
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::watch;

use crate::{ProviderResponse, ProviderTransport};

/// A classifier API supported by Pi's current built-in provider catalog.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClassifierApi {
    TypesafeSystemOne,
    CloudflareWorkersAiSystemOne,
    LlamaCppClassify,
    OpenAiDecisions,
}

impl ClassifierApi {
    /// Return the API identifier used by Pi's model catalog.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TypesafeSystemOne => "typesafe-system-one",
            Self::CloudflareWorkersAiSystemOne => "cloudflare-workers-ai-system-one",
            Self::LlamaCppClassify => "llama-cpp-classify",
            Self::OpenAiDecisions => "openai-decisions",
        }
    }
}

/// Input modality accepted by a classifier model.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ClassifierInputModality {
    Text,
    Image,
}

/// Provider-specific image encoding supported by System One-compatible APIs.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClassifierImageInput {
    /// TypeSafe assets map, referenced by name from the state.
    Assets,
    /// Clef data URL list.
    Images,
    /// OpenRouter data URL parts prepended to the state.
    StateImageUrls,
}

/// Compatibility settings used by System One classifier providers.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifierCompat {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_input: Option<ClassifierImageInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_image_opt_in_header: Option<bool>,
}

/// Per-million-token price for classifier model input/output.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifierCost {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiers: Vec<ClassifierCostTier>,
}

/// Price tier selected when a request exceeds its input token threshold.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifierCostTier {
    pub input_tokens_above: u64,
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

/// Token usage and catalog-derived cost for one classifier response.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifierUsage {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub total_tokens: f64,
    pub cost: ClassifierUsageCost,
}

/// Per-request cost calculated from the selected classifier model's catalog rates.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifierUsageCost {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub total: f64,
    pub total_from_provider: bool,
}

/// Catalog description for a structured classifier model.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifierModel {
    pub id: String,
    pub name: String,
    pub api: ClassifierApi,
    pub provider: String,
    pub base_url: String,
    pub input: Vec<ClassifierInputModality>,
    pub context_window: u64,
    pub cost: ClassifierCost,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<ClassifierCompat>,
}

/// Image data included alongside a classifier state.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifierImage {
    /// Base64-encoded image bytes.
    pub data: String,
    /// Image MIME type, such as `image/png` or `image/jpeg`.
    pub mime_type: String,
}

/// Describes a choice among named criteria.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ClassifierChoiceQuestion {
    pub instructions: String,
    pub criteria: BTreeMap<String, String>,
}

/// Describes a numeric score against ordered rubric levels.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ClassifierScoreQuestion {
    pub instructions: String,
    pub criteria: Vec<String>,
}

/// Describes the meanings of the two boolean outcomes.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ClassifierBoolCriteria {
    #[serde(rename = "true")]
    pub when_true: String,
    #[serde(rename = "false")]
    pub when_false: String,
}

/// One typed question sent with a classifier request.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClassifierQuestion {
    Bool {
        instructions: String,
        criteria: ClassifierBoolCriteria,
    },
    Choice {
        instructions: String,
        criteria: BTreeMap<String, String>,
    },
    Score {
        instructions: String,
        criteria: Vec<String>,
    },
}

/// Structured input to a classifier model.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifierContext {
    /// JSON object describing the state to evaluate.
    pub state: Map<String, Value>,
    /// Optional images judged together with the state.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ClassifierImage>,
    /// Stable question IDs and their type-specific descriptions.
    pub questions: BTreeMap<String, ClassifierQuestion>,
}

/// A typed classifier answer matching its corresponding question.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClassifierAnswer {
    Bool {
        probability: f64,
    },
    Choice {
        choice: String,
        probabilities: BTreeMap<String, f64>,
        confidence: f64,
    },
    Score {
        score: f64,
        confidence: f64,
    },
}

/// Whether classification completed, failed, or was cancelled.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ClassifierStopReason {
    Stop,
    Error,
    Aborted,
}

/// Result of a classifier request.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifierResult {
    pub api: ClassifierApi,
    pub provider: String,
    pub model: String,
    pub answers: BTreeMap<String, ClassifierAnswer>,
    /// Provider-reported token counts with cost estimated from the model catalog, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ClassifierUsage>,
    pub stop_reason: ClassifierStopReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// Unix timestamp in milliseconds.
    pub timestamp: u64,
}

/// Future returned by a classifier payload hook.
pub type ClassifierPayloadHookFuture<'a> =
    Pin<Box<dyn Future<Output = anyhow::Result<Option<Value>>> + Send + 'a>>;

/// Inspect, mutate, or replace the JSON payload before a classifier request is sent. Returning
/// `None` keeps the original value, including any in-place mutation.
pub type ClassifierPayloadHook = Arc<
    dyn for<'a> Fn(&'a mut Value, &'a ClassifierModel) -> ClassifierPayloadHookFuture<'a>
        + Send
        + Sync,
>;

/// Future returned by a classifier response hook.
pub type ClassifierResponseHookFuture<'a> =
    Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>>;

/// Observe response metadata after a successful response body has been parsed as JSON.
pub type ClassifierResponseHook = Arc<
    dyn for<'a> Fn(&'a ProviderResponse, &'a ClassifierModel) -> ClassifierResponseHookFuture<'a>
        + Send
        + Sync,
>;

/// Per-request settings shared by classifier APIs.
#[derive(Clone, Default)]
pub struct ClassifierOptions {
    /// Abort this request, including an in-flight HTTP exchange or retry delay.
    pub signal: Option<ClassifierSignal>,
    /// User-Agent and provider attribution headers for this caller.
    pub identity: Option<ClassifierClientIdentity>,
    /// Explicit API key. Provider configuration may supply one when this is absent.
    pub api_key: Option<String>,
    /// Header overrides applied after model-specific default headers.
    pub headers: BTreeMap<String, Option<String>>,
    /// Provider-scoped environment values, which take precedence over the process environment.
    pub env: BTreeMap<String, String>,
    /// Maximum time to spend on one attempt.
    pub timeout: Option<Duration>,
    /// Maximum number of retries after the initial request.
    pub max_retries: Option<u32>,
    /// Upper bound for a server-requested retry delay.
    pub max_retry_delay: Option<Duration>,
    /// Inspect or replace the request payload before its retry loop begins.
    pub on_payload: Option<ClassifierPayloadHook>,
    /// Observe response metadata after a successful JSON response is parsed.
    pub on_response: Option<ClassifierResponseHook>,
    /// Optional caller-provided HTTP transport for classifier requests.
    pub http_transport: Option<Arc<dyn ProviderTransport>>,
    /// Probability temperature used by APIs that support it.
    pub temperature: Option<f64>,
}

impl std::fmt::Debug for ClassifierOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ClassifierOptions")
            .field("signal", &self.signal)
            .field("identity", &self.identity)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("headers", &self.headers.as_ref().map(|_| "[configured]"))
            .field("env", &self.env.as_ref().map(|_| "[REDACTED]"))
            .field("timeout", &self.timeout)
            .field("max_retries", &self.max_retries)
            .field("max_retry_delay", &self.max_retry_delay)
            .field("on_payload", &self.on_payload.as_ref().map(|_| "[hook]"))
            .field("on_response", &self.on_response.as_ref().map(|_| "[hook]"))
            .field(
                "http_transport",
                &self.http_transport.as_ref().map(|_| "[configured]"),
            )
            .field("temperature", &self.temperature)
            .finish()
    }
}

/// Cloneable, cooperative cancellation signal for classifier requests.
#[derive(Clone, Debug)]
pub struct ClassifierSignal {
    cancelled: watch::Sender<bool>,
}

impl ClassifierSignal {
    /// Create a signal that has not been aborted.
    pub fn new() -> Self {
        let (cancelled, _) = watch::channel(false);
        Self { cancelled }
    }

    /// Abort all classifier requests using a clone of this signal.
    pub fn abort(&self) {
        self.cancelled.send_replace(true);
    }

    /// Return whether this signal has already been aborted.
    pub fn is_aborted(&self) -> bool {
        *self.cancelled.borrow()
    }

    pub(crate) async fn aborted(&self) {
        let mut receiver = self.cancelled.subscribe();
        loop {
            if *receiver.borrow_and_update() {
                return;
            }
            if receiver.changed().await.is_err() {
                return;
            }
        }
    }
}

impl Default for ClassifierSignal {
    fn default() -> Self {
        Self::new()
    }
}

/// User-Agent format used by classifier provider requests.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClassifierUserAgent {
    /// A short product-only value (`vanora`).
    Short,
    /// A detailed value including package version, platform, Rust runtime, and architecture.
    Detailed,
    /// Use this exact User-Agent value.
    Custom(String),
}

/// Provider attribution sent by APIs that recognize client metadata.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifierAttribution {
    pub name: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub categories: Vec<String>,
}

/// Configurable caller identity, matching pi-ai's `ClientIdentity` fields.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifierClientIdentity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<ClassifierUserAgent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<ClassifierAttribution>,
}

impl ClassifierClientIdentity {
    /// Format this identity's User-Agent. The default is the detailed Vanora identity.
    pub fn format_user_agent(&self) -> String {
        match self.user_agent.as_ref() {
            Some(ClassifierUserAgent::Short) => "vanora".to_owned(),
            Some(ClassifierUserAgent::Custom(value)) => value.clone(),
            Some(ClassifierUserAgent::Detailed) | None => format!(
                "vanora/{} ({}; rust; {})",
                self.version.as_deref().unwrap_or(env!("CARGO_PKG_VERSION")),
                std::env::consts::OS,
                std::env::consts::ARCH
            ),
        }
    }
}

/// Race an adapter operation against its optional abort signal.
pub(crate) async fn with_signal<T>(
    signal: Option<&ClassifierSignal>,
    operation: impl Future<Output = T>,
) -> Option<T> {
    match signal {
        Some(signal) => tokio::select! {
            biased;
            _ = signal.aborted() => None,
            result = operation => Some(result),
        },
        None => Some(operation.await),
    }
}

/// Build the common aborted classifier result.
pub(crate) fn aborted_result(model: &ClassifierModel) -> ClassifierResult {
    ClassifierResult {
        api: model.api,
        provider: model.provider.clone(),
        model: model.id.clone(),
        answers: BTreeMap::new(),
        usage: None,
        stop_reason: ClassifierStopReason::Aborted,
        error_message: None,
        timestamp: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
            .unwrap_or_default(),
    }
}

/// Identity headers shared by the HTTP classifier adapters. They are inserted before model and
/// request headers so the latter retain pi-ai's documented override order.
pub(crate) fn identity_headers(
    model: &ClassifierModel,
    identity: Option<&ClassifierClientIdentity>,
) -> BTreeMap<String, String> {
    let identity = identity.cloned().unwrap_or_default();
    let mut headers = BTreeMap::from([("user-agent".to_owned(), identity.format_user_agent())]);
    let Some(attribution) = identity.attribution else {
        return headers;
    };

    let openrouter = model.provider == "openrouter" || model.base_url.contains("openrouter.ai");
    if openrouter {
        headers.insert("HTTP-Referer".to_owned(), attribution.url);
        headers.insert("X-OpenRouter-Title".to_owned(), attribution.name);
        if !attribution.categories.is_empty() {
            headers.insert(
                "X-OpenRouter-Categories".to_owned(),
                attribution.categories.join(","),
            );
        }
    } else if model.provider == "nvidia" || model.base_url.contains("integrate.api.nvidia.com") {
        let mut chars = attribution.name.chars();
        let origin = chars
            .next()
            .map(|first| first.to_uppercase().chain(chars).collect())
            .unwrap_or_default();
        headers.insert("X-BILLING-INVOKE-ORIGIN".to_owned(), origin);
    } else if model.provider == "opencode"
        || model.provider == "opencode-go"
        || model.base_url.contains("opencode.ai")
    {
        headers.insert("x-opencode-client".to_owned(), attribution.name);
    }
    headers
}

/// Boxed asynchronous classifier result future, kept object-safe for API dispatch.
pub type ClassifierFuture<'a> = Pin<Box<dyn Future<Output = ClassifierResult> + Send + 'a>>;

/// An asynchronous implementation of one or more classifier APIs.
pub trait ClassifierProvider: Send + Sync {
    /// Classify structured state and return a typed result.
    fn classify<'a>(
        &'a self,
        model: &'a ClassifierModel,
        context: &'a ClassifierContext,
        options: &'a ClassifierOptions,
    ) -> ClassifierFuture<'a>;
}

/// Parse the native classifier usage shape and estimate cost using the same
/// input-token tier selection as Pi's model catalog.
pub(crate) fn parse_usage(
    value: Option<&Value>,
    model: &ClassifierModel,
) -> Option<ClassifierUsage> {
    let usage = value?.as_object()?;
    if !usage.contains_key("input_tokens") && !usage.contains_key("output_tokens") {
        return None;
    }
    let input = token_count(usage.get("input_tokens"));
    let output = token_count(usage.get("output_tokens"));
    let cache_read = 0.0;
    let cache_write = 0.0;
    let input_tokens = input + cache_read + cache_write;
    let mut rates = (
        model.cost.input,
        model.cost.output,
        model.cost.cache_read,
        model.cost.cache_write,
    );
    let mut matched_threshold = -1.0;
    for tier in &model.cost.tiers {
        let threshold = tier.input_tokens_above as f64;
        if input_tokens > threshold && threshold > matched_threshold {
            rates = (tier.input, tier.output, tier.cache_read, tier.cache_write);
            matched_threshold = threshold;
        }
    }
    let cost_input = rates.0 / 1_000_000.0 * input;
    let cost_output = rates.1 / 1_000_000.0 * output;
    let cost_cache_read = rates.2 / 1_000_000.0 * cache_read;
    let cost_cache_write = rates.3 / 1_000_000.0 * cache_write;
    Some(ClassifierUsage {
        input,
        output,
        cache_read,
        cache_write,
        total_tokens: input + output,
        cost: ClassifierUsageCost {
            input: cost_input,
            output: cost_output,
            cache_read: cost_cache_read,
            cache_write: cost_cache_write,
            total: cost_input + cost_output + cost_cache_read + cost_cache_write,
            total_from_provider: false,
        },
    })
}

fn token_count(value: Option<&Value>) -> f64 {
    value
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or_default()
}
