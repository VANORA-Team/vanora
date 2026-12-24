//! Public types and provider contract for structured classifier models.

use std::{
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::watch;

use crate::runtime::{ProviderResponse, ProviderTransport};

/// Insertion-preserving map used for classifier objects with JavaScript property-order rules.
pub type ClassifierOrderedMap<V> = IndexMap<String, V>;

/// A classifier API supported by Pi's current built-in provider catalog.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClassifierApi {
    TypesafeSystemOne,
    CloudflareWorkersAiSystemOne,
    LlamaCppClassify,
    PiDecision,
    #[serde(rename = "openai-decisions")]
    OpenAiDecisions,
}

impl ClassifierApi {
    /// Return the API identifier used by Pi's model catalog.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TypesafeSystemOne => "typesafe-system-one",
            Self::CloudflareWorkersAiSystemOne => "cloudflare-workers-ai-system-one",
            Self::PiDecision => "pi-decision",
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
    #[serde(with = "js_ordered_indexmap_serde")]
    pub criteria: ClassifierOrderedMap<String>,
}

/// Describes a numeric score against ordered rubric levels.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ClassifierScoreQuestion {
    pub instructions: String,
    pub criteria: Vec<String>,
}

/// Describes the meanings of the two boolean outcomes.
///
/// The input property order is retained because pi-ai passes this object through to payload
/// hooks before JSON serialization.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClassifierBoolCriteria {
    pub when_true: String,
    pub when_false: String,
    property_order: Vec<String>,
    extra_properties: IndexMap<String, Value>,
}

impl ClassifierBoolCriteria {
    /// Create boolean criteria using the usual `true`, then `false`, property order.
    pub fn new(when_true: impl Into<String>, when_false: impl Into<String>) -> Self {
        Self {
            when_true: when_true.into(),
            when_false: when_false.into(),
            property_order: vec!["true".to_owned(), "false".to_owned()],
            extra_properties: IndexMap::new(),
        }
    }
}

impl<'de> Deserialize<'de> for ClassifierBoolCriteria {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct CriteriaVisitor;

        impl<'de> serde::de::Visitor<'de> for CriteriaVisitor {
            type Value = ClassifierBoolCriteria;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("an object with string `true` and `false` criteria")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                use serde::de::Error as _;

                let mut when_true = None;
                let mut when_false = None;
                let mut property_order = Vec::new();
                let mut extra_properties = IndexMap::new();
                while let Some(key) = map.next_key::<String>()? {
                    if !property_order.contains(&key) {
                        property_order.push(key.clone());
                    }
                    match key.as_str() {
                        "true" => when_true = Some(map.next_value::<String>()?),
                        "false" => when_false = Some(map.next_value::<String>()?),
                        _ => {
                            extra_properties.insert(key, map.next_value::<Value>()?);
                        }
                    }
                }
                Ok(ClassifierBoolCriteria {
                    when_true: when_true.ok_or_else(|| A::Error::missing_field("true"))?,
                    when_false: when_false.ok_or_else(|| A::Error::missing_field("false"))?,
                    property_order,
                    extra_properties,
                })
            }
        }

        deserializer.deserialize_map(CriteriaVisitor)
    }
}

impl Serialize for ClassifierBoolCriteria {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap as _;

        let mut map = serializer.serialize_map(Some(2 + self.extra_properties.len()))?;
        let mut emitted = Vec::<&str>::new();
        for key in &self.property_order {
            if emitted.contains(&key.as_str()) {
                continue;
            }
            match key.as_str() {
                "true" => map.serialize_entry("true", &self.when_true)?,
                "false" => map.serialize_entry("false", &self.when_false)?,
                _ => {
                    if let Some(value) = self.extra_properties.get(key) {
                        map.serialize_entry(key, value)?;
                    }
                }
            }
            emitted.push(key);
        }
        for (key, value) in [("true", &self.when_true), ("false", &self.when_false)] {
            if !emitted.contains(&key) {
                map.serialize_entry(key, value)?;
            }
        }
        for (key, value) in &self.extra_properties {
            if !emitted.contains(&key.as_str()) {
                map.serialize_entry(key, value)?;
            }
        }
        map.end()
    }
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
        #[serde(with = "js_ordered_indexmap_serde")]
        criteria: ClassifierOrderedMap<String>,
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
    #[serde(with = "js_ordered_json_object_serde")]
    pub state: Map<String, Value>,
    /// Optional images judged together with the state.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ClassifierImage>,
    /// Stable question IDs and their type-specific descriptions.
    #[serde(with = "js_ordered_indexmap_serde")]
    pub questions: ClassifierOrderedMap<ClassifierQuestion>,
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
        #[serde(with = "js_ordered_indexmap_serde")]
        probabilities: ClassifierOrderedMap<f64>,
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
    #[serde(with = "js_ordered_indexmap_serde")]
    pub answers: ClassifierOrderedMap<ClassifierAnswer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    /// Provider-reported token counts with cost estimated from the model catalog, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ClassifierUsage>,
    pub stop_reason: ClassifierStopReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// Unix timestamp in milliseconds.
    pub timestamp: u64,
}

/// Return object entries in the order produced by JavaScript's `Object.keys`:
/// array-index keys first in numeric order, followed by other string keys in insertion order.
pub(crate) fn js_ordered_entries<'a, V>(
    entries: impl Iterator<Item = (&'a String, &'a V)>,
) -> Vec<(&'a String, &'a V)> {
    let mut entries = entries.collect::<Vec<_>>();
    entries.sort_by(|(left, _), (right, _)| compare_js_object_keys(left, right));
    entries
}

pub(crate) fn js_ordered_indexmap<V>(map: IndexMap<String, V>) -> IndexMap<String, V> {
    let mut entries = map.into_iter().collect::<Vec<_>>();
    entries.sort_by(|(left, _), (right, _)| compare_js_object_keys(left, right));
    entries.into_iter().collect()
}

/// Apply the model-level image capability check that Pi's `Models.classify` performs before
/// dispatching to a classifier API implementation.
pub(crate) fn validate_classifier_input_supported(
    model: &ClassifierModel,
    context: &ClassifierContext,
) -> Result<(), String> {
    if !context.images.is_empty() && !model.input.contains(&ClassifierInputModality::Image) {
        return Err(format!(
            "Model {}/{} does not accept image input",
            model.provider, model.id
        ));
    }
    Ok(())
}

/// Build the input-validation result produced by Pi's model-level classifier boundary before
/// provider authentication or API dispatch runs.
pub(crate) fn unsupported_classifier_input_result(
    model: &ClassifierModel,
    message: String,
    aborted: bool,
) -> ClassifierResult {
    ClassifierResult {
        api: model.api,
        provider: model.provider.clone(),
        model: model.id.clone(),
        answers: IndexMap::new(),
        response_id: None,
        usage: None,
        stop_reason: if aborted {
            ClassifierStopReason::Aborted
        } else {
            ClassifierStopReason::Error
        },
        error_message: Some(message),
        timestamp: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
            .unwrap_or_default(),
    }
}

/// Recursively reorder JSON objects to match JavaScript's `JSON.stringify` property order.
pub(crate) fn js_order_classifier_value(value: Value) -> Value {
    match value {
        Value::Object(object) => {
            let mut entries = object.into_iter().collect::<Vec<_>>();
            entries.sort_by(|(left, _), (right, _)| compare_js_object_keys(left, right));
            let mut ordered = Map::with_capacity(entries.len());
            for (key, value) in entries {
                ordered.insert(key, js_order_classifier_value(value));
            }
            Value::Object(ordered)
        }
        Value::Array(values) => {
            Value::Array(values.into_iter().map(js_order_classifier_value).collect())
        }
        value => value,
    }
}

fn compare_js_object_keys(left: &str, right: &str) -> std::cmp::Ordering {
    match (js_array_index(left), js_array_index(right)) {
        (Some(left), Some(right)) => left.cmp(&right),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

fn js_array_index(key: &str) -> Option<u32> {
    if key == "0" {
        return Some(0);
    }
    let bytes = key.as_bytes();
    if bytes.is_empty()
        || !matches!(bytes[0], b'1'..=b'9')
        || !bytes[1..].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    key.parse::<u64>()
        .ok()
        .filter(|index| *index < u64::from(u32::MAX))
        .map(|index| index as u32)
}

mod js_ordered_indexmap_serde {
    use indexmap::IndexMap;
    use serde::{Deserialize, Deserializer, Serialize, Serializer, ser::SerializeMap};

    use super::{js_ordered_entries, js_ordered_indexmap};

    pub fn serialize<S, V>(map: &IndexMap<String, V>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
        V: Serialize,
    {
        let mut serialized = serializer.serialize_map(Some(map.len()))?;
        for (key, value) in js_ordered_entries(map.iter()) {
            serialized.serialize_entry(key, value)?;
        }
        serialized.end()
    }

    pub fn deserialize<'de, D, V>(deserializer: D) -> Result<IndexMap<String, V>, D::Error>
    where
        D: Deserializer<'de>,
        V: Deserialize<'de>,
    {
        let map = IndexMap::<String, V>::deserialize(deserializer)?;
        Ok(js_ordered_indexmap(map))
    }
}

mod js_ordered_json_object_serde {
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};
    use serde_json::{Map, Value};

    use super::js_order_classifier_value;

    pub fn serialize<S>(object: &Map<String, Value>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        js_order_classifier_value(Value::Object(object.clone())).serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Map<String, Value>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        match js_order_classifier_value(value) {
            Value::Object(object) => Ok(object),
            _ => Err(D::Error::custom("classifier state must be a JSON object")),
        }
    }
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
    /// Optional session identifier sent to Radius.
    pub session_id: Option<String>,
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
            .field(
                "headers",
                &(!self.headers.is_empty()).then_some("[configured]"),
            )
            .field("env", &(!self.env.is_empty()).then_some("[REDACTED]"))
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

/// Build the common aborted classifier result.
pub(crate) fn aborted_result(model: &ClassifierModel) -> ClassifierResult {
    ClassifierResult {
        api: model.api,
        provider: model.provider.clone(),
        model: model.id.clone(),
        answers: IndexMap::new(),
        response_id: None,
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
    } else if model.provider == "nvidia"
        || base_url_has_hostname(&model.base_url, "integrate.api.nvidia.com")
    {
        let mut chars = attribution.name.chars();
        let origin = chars
            .next()
            .map(|first| first.to_uppercase().chain(chars).collect())
            .unwrap_or_default();
        headers.insert("X-BILLING-INVOKE-ORIGIN".to_owned(), origin);
    } else if model.provider == "opencode"
        || model.provider == "opencode-go"
        || base_url_has_hostname(&model.base_url, "opencode.ai")
    {
        headers.insert("x-opencode-client".to_owned(), attribution.name);
    }
    headers
}

fn base_url_has_hostname(base_url: &str, expected: &str) -> bool {
    reqwest::Url::parse(base_url)
        .ok()
        .and_then(|url| {
            url.host_str()
                .map(|hostname| hostname.eq_ignore_ascii_case(expected))
        })
        .unwrap_or(false)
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
    Some(estimate_usage(model, input, output, 0.0, 0.0))
}

/// Price cached and uncached tokens at the tier selected by the complete input.
pub(super) fn estimate_usage(
    model: &ClassifierModel,
    input: f64,
    output: f64,
    cache_read: f64,
    cache_write: f64,
) -> ClassifierUsage {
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
    ClassifierUsage {
        input,
        output,
        cache_read,
        cache_write,
        total_tokens: input_tokens + output,
        cost: ClassifierUsageCost {
            input: cost_input,
            output: cost_output,
            cache_read: cost_cache_read,
            cache_write: cost_cache_write,
            total: cost_input + cost_output + cost_cache_read + cost_cache_write,
            total_from_provider: false,
        },
    }
}

pub(super) fn token_count(value: Option<&Value>) -> f64 {
    value
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or_default()
}

/// Deterministic in-process HTTP substitutes used by classifier adapter tests.
#[cfg(test)]
pub(crate) mod test_support {
    use std::{
        collections::{BTreeMap, VecDeque},
        future::Future,
        pin::Pin,
        sync::{Arc, Mutex},
    };

    use serde_json::Value;

    use crate::runtime::{
        ProviderBodySender, ProviderHttpRequest, ProviderHttpResponse, ProviderResponse,
        ProviderResponseBody, ProviderTransport, ProviderTransportError,
    };

    /// One scripted response returned by [`MockTransport`].
    #[derive(Clone, Debug)]
    pub(crate) struct MockResponse {
        pub status: u16,
        pub headers: BTreeMap<String, String>,
        pub body: Vec<u8>,
        pub body_error: Option<String>,
        pub stall: bool,
    }

    impl MockResponse {
        pub(crate) fn new(status: u16, body: impl Into<Vec<u8>>) -> Self {
            Self {
                status,
                headers: BTreeMap::new(),
                body: body.into(),
                body_error: None,
                stall: false,
            }
        }

        pub(crate) fn json(body: &Value) -> Self {
            Self::new(200, serde_json::to_vec(body).expect("test JSON serializes"))
        }

        pub(crate) fn with_header(
            mut self,
            name: impl Into<String>,
            value: impl Into<String>,
        ) -> Self {
            self.headers.insert(name.into(), value.into());
            self
        }

        /// Keep the response body open without producing chunks until the caller times out or
        /// aborts.
        pub(crate) fn stalled(status: u16) -> Self {
            Self {
                status,
                headers: BTreeMap::new(),
                body: Vec::new(),
                body_error: None,
                stall: true,
            }
        }

        /// Deliver `self.body` first, then keep the stream open until the caller aborts.
        pub(crate) fn stalled_after(mut self) -> Self {
            self.stall = true;
            self
        }
    }

    type Handler = Box<dyn Fn(&ProviderHttpRequest) -> MockResponse + Send + Sync>;

    /// Captures every provider request and answers from a handler or a response queue.
    pub(crate) struct MockTransport {
        handler: Handler,
        requests: Mutex<Vec<ProviderHttpRequest>>,
        open_bodies: Mutex<Vec<ProviderBodySender>>,
    }

    impl MockTransport {
        pub(crate) fn with_handler(
            handler: impl Fn(&ProviderHttpRequest) -> MockResponse + Send + Sync + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                handler: Box::new(handler),
                requests: Mutex::new(Vec::new()),
                open_bodies: Mutex::new(Vec::new()),
            })
        }

        pub(crate) fn with_responses(responses: Vec<MockResponse>) -> Arc<Self> {
            let responses = Arc::new(Mutex::new(VecDeque::from(responses)));
            Self::with_handler(move |_| {
                responses
                    .lock()
                    .expect("response queue is not poisoned")
                    .pop_front()
                    .unwrap_or_else(|| MockResponse::new(599, "no scripted test response"))
            })
        }

        pub(crate) fn request_count(&self) -> usize {
            self.requests
                .lock()
                .expect("request log is not poisoned")
                .len()
        }

        pub(crate) fn requests(&self) -> Vec<ProviderHttpRequest> {
            self.requests
                .lock()
                .expect("request log is not poisoned")
                .clone()
        }

        pub(crate) fn request(&self, index: usize) -> ProviderHttpRequest {
            self.requests()
                .get(index)
                .unwrap_or_else(|| panic!("missing captured request {index}"))
                .clone()
        }

        pub(crate) fn request_body(&self, index: usize) -> Value {
            let request = self.request(index);
            serde_json::from_slice(
                request
                    .body
                    .as_deref()
                    .expect("captured request has a JSON body"),
            )
            .expect("captured request body is valid JSON")
        }
    }

    impl ProviderTransport for MockTransport {
        fn send<'a>(
            &'a self,
            request: ProviderHttpRequest,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<ProviderHttpResponse>> + Send + 'a>>
        {
            let response = (self.handler)(&request);
            self.requests
                .lock()
                .expect("request log is not poisoned")
                .push(request);
            let metadata = ProviderResponse {
                status: response.status,
                status_text: None,
                headers: response
                    .headers
                    .iter()
                    .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
                    .collect(),
            };
            let (sender, body) = ProviderResponseBody::channel(1);
            match response.body_error {
                Some(message) => Box::pin(async move {
                    let _ = sender.send(Err(ProviderTransportError(message))).await;
                    Ok(ProviderHttpResponse { metadata, body })
                }),
                None if response.stall => {
                    let body_bytes = response.body;
                    let open_bodies = &self.open_bodies;
                    Box::pin(async move {
                        if !body_bytes.is_empty() {
                            let _ = sender.send(Ok(body_bytes)).await;
                        }
                        open_bodies
                            .lock()
                            .expect("open body list is not poisoned")
                            .push(sender);
                        Ok(ProviderHttpResponse { metadata, body })
                    })
                }
                None => {
                    let body_bytes = response.body;
                    Box::pin(async move {
                        let _ = sender.send(Ok(body_bytes)).await;
                        drop(sender);
                        Ok(ProviderHttpResponse { metadata, body })
                    })
                }
            }
        }
    }
}
