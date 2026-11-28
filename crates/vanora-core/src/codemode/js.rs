//! The rquickjs bridge: the QuickJS runtime, its host functions, and the
//! `models` operations those functions expose to scripts.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant as StdInstant},
};

use futures_util::future::BoxFuture;
use rquickjs::function::Async;
use rquickjs::{AsyncContext, AsyncRuntime, CatchResultExt, Function};
use serde::Serialize;
use serde_json::Value;
use tokio::{
    sync::{Semaphore, mpsc, oneshot},
    time::Instant as TokioInstant,
};

use super::{
    MAX_STORE_TOTAL_CHARS, MAX_STORE_VALUE_CHARS,
    declarations::{ToolManifestEntry, ToolSearchEntry, encode_discovery_response},
};
use crate::{
    CancellationToken, ClassifierContext, ClassifierOptions, ModelConfig, ProviderKind,
    ProviderRequestOptions, ProviderUsage, ProviderUsageCost, SubagentConfig,
    classifier::ClassifierSignal,
    classify,
    images::{ImagesContext, ImagesOptions},
    model_catalog::{classifier_models, image_models},
    provider::{
        all_providers, configured_chat_models_with_config, provider_spec, resolve_provider_auth,
    },
    tools::ToolResult,
};

const MAX_MEMORY_BYTES: usize = 256 * 1024 * 1024;
const MAX_STACK_BYTES: usize = 512 * 1024;
pub(super) const MAX_TOOL_QUEUE: usize = 8;
const MAX_OUTPUT_CHARS: usize = 16 * 1024 * 1024;
const MAX_OUTPUT_ITEMS: usize = 100_000;
/// Maximum continuous synchronous JavaScript execution allowed without yielding
/// to an async host tool/model call. Prevents infinite synchronous loops such as
/// `while (true) {}` from running forever when no explicit `timeout_ms` is set.
const DEFAULT_SYNC_CPU_LIMIT: Duration = Duration::from_secs(30);
const PRELUDE_SOURCE: &str = include_str!("../codemode_prelude.js");

#[cfg(test)]
static TEST_SYNC_CPU_LIMIT_MS: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
pub(super) fn set_test_sync_cpu_limit(limit: Option<Duration>) {
    TEST_SYNC_CPU_LIMIT_MS.store(
        limit.map_or(0, |duration| {
            duration.as_millis().min(u128::from(u64::MAX)) as u64
        }),
        Ordering::Release,
    );
}

fn sync_cpu_limit() -> Duration {
    #[cfg(test)]
    {
        let override_ms = TEST_SYNC_CPU_LIMIT_MS.load(Ordering::Acquire);
        if override_ms > 0 {
            return Duration::from_millis(override_ms);
        }
    }
    DEFAULT_SYNC_CPU_LIMIT
}

pub(super) enum ScriptFailure {
    Script(String),
    Timeout,
    Aborted,
    Sandbox(String),
}

pub(super) struct NestedToolCall {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) input: Value,
    pub(super) reply: oneshot::Sender<BridgeReply>,
}

pub(super) struct ModelCall {
    pub(super) operation: String,
    pub(super) arguments: Value,
    pub(super) reply: oneshot::Sender<BridgeReply>,
}

pub(super) type NestedCallFuture<'a> =
    BoxFuture<'a, (usize, oneshot::Sender<BridgeReply>, ToolResult, StdInstant)>;
pub(super) type SubagentCallFuture<'a> = BoxFuture<
    'a,
    (
        usize,
        oneshot::Sender<BridgeReply>,
        ToolResult,
        StdInstant,
        HashSet<String>,
    ),
>;
pub(super) type ModelCallFuture<'a> = BoxFuture<
    'a,
    (
        Option<usize>,
        oneshot::Sender<BridgeReply>,
        ModelCallOutcome,
    ),
>;

#[derive(Serialize)]
pub(super) struct BridgeReply {
    pub(super) ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) value: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) error: Option<String>,
}

struct PendingCallGuard(Arc<AtomicUsize>);

impl PendingCallGuard {
    fn new(pending_calls: Arc<AtomicUsize>) -> Self {
        pending_calls.fetch_add(1, Ordering::AcqRel);
        Self(pending_calls)
    }
}

impl Drop for PendingCallGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

const MAX_CONCURRENT_MODEL_CALLS: usize = 4;

pub(super) struct CodeModeModelRuntime {
    config: Arc<ModelConfig>,
    cancellation: CancellationToken,
    semaphore: Arc<Semaphore>,
    active_kind: ProviderKind,
    active_provider: String,
    active_api_key: Option<String>,
    active_base_url: Option<String>,
    request_options: ProviderRequestOptions,
    provider_overrides: HashMap<String, (Option<String>, Option<String>)>,
}

pub(super) struct ModelCallOutcome {
    pub(super) reply: BridgeReply,
    pub(super) status: &'static str,
    pub(super) error: Option<String>,
    pub(super) cost: Option<f64>,
    pub(super) usage: Option<ProviderUsage>,
}

impl ModelCallOutcome {
    fn ok(value: Value) -> Self {
        Self {
            reply: BridgeReply {
                ok: true,
                value: Some(value),
                error: None,
            },
            status: "ok",
            error: None,
            cost: None,
            usage: None,
        }
    }

    pub(super) fn error(message: String) -> Self {
        Self {
            reply: BridgeReply {
                ok: false,
                value: None,
                error: Some(message.clone()),
            },
            status: "error",
            error: Some(message),
            cost: None,
            usage: None,
        }
    }

    fn model_result(value: Value) -> Self {
        let status = match value
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or("error")
        {
            "stop" => "ok",
            "aborted" => "cancelled",
            _ => "error",
        };
        let error = value
            .get("errorMessage")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let cost = value.pointer("/usage/cost/total").and_then(Value::as_f64);
        let usage = provider_usage_from_value(&value);
        Self {
            reply: BridgeReply {
                ok: true,
                value: Some(value),
                error: None,
            },
            status,
            error,
            cost,
            usage,
        }
    }
}

fn usage_u64(value: Option<&Value>) -> u64 {
    value
        .and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_f64().map(|number| number.max(0.0).round() as u64))
        })
        .unwrap_or_default()
}

fn usage_optional_u64(value: Option<&Value>) -> Option<u64> {
    value.and_then(|value| {
        value
            .as_u64()
            .or_else(|| value.as_f64().map(|number| number.max(0.0).round() as u64))
    })
}

fn provider_usage_from_value(value: &Value) -> Option<ProviderUsage> {
    let usage = value.get("usage")?;
    let cost = usage.get("cost");
    Some(ProviderUsage {
        input_tokens: usage_u64(usage.get("input")),
        output_tokens: usage_u64(usage.get("output")),
        cache_read_tokens: usage_u64(usage.get("cacheRead")),
        cache_write_tokens: usage_u64(usage.get("cacheWrite")),
        cost: cost.map(|cost| ProviderUsageCost {
            input: cost
                .get("input")
                .and_then(Value::as_f64)
                .unwrap_or_default(),
            output: cost
                .get("output")
                .and_then(Value::as_f64)
                .unwrap_or_default(),
            cache_read: cost
                .get("cacheRead")
                .and_then(Value::as_f64)
                .unwrap_or_default(),
            cache_write: cost
                .get("cacheWrite")
                .and_then(Value::as_f64)
                .unwrap_or_default(),
            total: cost
                .get("total")
                .and_then(Value::as_f64)
                .unwrap_or_default(),
            total_from_provider: cost.get("totalFromProvider").and_then(Value::as_bool),
        }),
        cache_write_1h_tokens: usage_optional_u64(usage.get("cacheWrite1h")),
        reasoning_tokens: usage_optional_u64(usage.get("reasoning")),
        total_tokens: usage_u64(usage.get("totalTokens")),
    })
}

pub(super) fn merge_provider_usage(
    current: Option<ProviderUsage>,
    next: ProviderUsage,
) -> ProviderUsage {
    let mut current = current.unwrap_or_default();
    current.input_tokens = current.input_tokens.saturating_add(next.input_tokens);
    current.output_tokens = current.output_tokens.saturating_add(next.output_tokens);
    current.cache_read_tokens = current
        .cache_read_tokens
        .saturating_add(next.cache_read_tokens);
    current.cache_write_tokens = current
        .cache_write_tokens
        .saturating_add(next.cache_write_tokens);
    current.total_tokens = current.total_tokens.saturating_add(next.total_tokens);
    current.cache_write_1h_tokens =
        add_optional_u64(current.cache_write_1h_tokens, next.cache_write_1h_tokens);
    current.reasoning_tokens = add_optional_u64(current.reasoning_tokens, next.reasoning_tokens);
    current.cost = match (current.cost, next.cost) {
        (None, None) => None,
        (Some(mut current), Some(next)) => {
            current.input += next.input;
            current.output += next.output;
            current.cache_read += next.cache_read;
            current.cache_write += next.cache_write;
            current.total += next.total;
            current.total_from_provider = current.total_from_provider.or(next.total_from_provider);
            Some(current)
        }
        (Some(current), None) => Some(current),
        (None, Some(next)) => Some(next),
    };
    current
}

fn add_optional_u64(current: Option<u64>, next: Option<u64>) -> Option<u64> {
    match (current, next) {
        (Some(current), Some(next)) => Some(current.saturating_add(next)),
        (current, None) => current,
        (None, next) => next,
    }
}

impl CodeModeModelRuntime {
    pub(super) fn new(cancellation: &CancellationToken, subagent_config: &SubagentConfig) -> Self {
        let active_api_key = subagent_config.api_key_override.clone().or_else(|| {
            (!subagent_config.api_key.is_empty()).then(|| subagent_config.api_key.clone())
        });
        let active_base_url = subagent_config
            .base_url_override
            .clone()
            .or_else(|| subagent_config.base_url.clone());
        Self {
            config: ModelConfig::load_default_shared().unwrap_or_default(),
            cancellation: cancellation.clone(),
            semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_MODEL_CALLS)),
            active_kind: subagent_config.provider.clone(),
            active_provider: subagent_config.provider.id().to_owned(),
            active_api_key,
            active_base_url,
            request_options: subagent_config.request_options.clone(),
            provider_overrides: subagent_config.provider_overrides_map(),
        }
    }

    async fn resolve_auth(
        &self,
        provider: &str,
        kind: ProviderKind,
    ) -> Result<crate::provider::ResolvedProviderAuth, String> {
        let active = provider == self.active_provider;
        let provider_override = self.provider_overrides.get(provider);
        let explicit_key = if active {
            self.active_api_key.clone()
        } else {
            provider_override.and_then(|(api_key, _)| api_key.clone())
        };
        let base_url = if active {
            self.active_base_url.as_deref()
        } else {
            provider_override.and_then(|(_, base_url)| base_url.as_deref())
        };
        let allow_generic_api_key = active || provider_override.is_some();
        let mut auth = resolve_provider_auth(kind, explicit_key, base_url, allow_generic_api_key)
            .await
            .map_err(|error| format!("{error:#}"))?;
        if let Some(env) = &self.request_options.env {
            let target = auth.request_options.env.get_or_insert_with(BTreeMap::new);
            for (key, value) in env {
                target.insert(key.clone(), value.clone());
            }
        }
        if let Some(headers) = &self.request_options.headers {
            let target = auth
                .request_options
                .headers
                .get_or_insert_with(BTreeMap::new);
            for (key, value) in headers {
                target.insert(key.clone(), value.clone());
            }
        }
        if self.request_options.timeout_ms.is_some() {
            auth.request_options.timeout_ms = self.request_options.timeout_ms;
        }
        if self.request_options.max_retries.is_some() {
            auth.request_options.max_retries = self.request_options.max_retries;
        }
        if self.request_options.max_retry_delay_ms.is_some() {
            auth.request_options.max_retry_delay_ms = self.request_options.max_retry_delay_ms;
        }
        if self.request_options.temperature.is_some() {
            auth.request_options.temperature = self.request_options.temperature;
        }
        Ok(auth)
    }

    fn provider_ids(&self) -> Vec<String> {
        let mut ids = all_providers()
            .iter()
            .map(|provider| provider.id.to_owned())
            .collect::<Vec<_>>();
        for id in self.config.provider_ids() {
            if !ids.iter().any(|existing| existing == id) {
                ids.push(id.to_owned());
            }
        }
        ids
    }

    fn model_type(value: Option<&Value>) -> Result<&'static str, String> {
        match value.and_then(Value::as_str) {
            Some("chat") => Ok("chat"),
            Some("image") => Ok("image"),
            Some("classifier") => Ok("classifier"),
            Some(other) => Err(format!(
                "Unknown model type {other:?}. Use \"chat\", \"image\", or \"classifier\"."
            )),
            None => Err("model type must be a string".to_owned()),
        }
    }

    fn optional_provider(value: Option<&Value>) -> Result<Option<&str>, String> {
        match value {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(provider)) => Ok(Some(provider)),
            Some(_) => Err("provider must be a string".to_owned()),
        }
    }

    fn model_json(value: Value, model_type: &str) -> Value {
        let mut object = value.as_object().cloned().unwrap_or_default();
        object.remove("headers");
        object.insert("type".to_owned(), Value::String(model_type.to_owned()));
        Value::Object(object)
    }

    fn models_of_type(&self, model_type: &str, provider: Option<&str>) -> Result<Value, String> {
        let models = match model_type {
            "chat" => {
                let providers = provider
                    .map_or_else(|| self.provider_ids(), |provider| vec![provider.to_owned()]);
                let mut models = Vec::new();
                for provider in providers {
                    for model in self
                        .config
                        .chat_models(&provider)
                        .map_err(|error| format!("{error:#}"))?
                    {
                        models.push(Self::model_json(
                            model
                                .to_pi_model_value()
                                .map_err(|error| error.to_string())?,
                            "chat",
                        ));
                    }
                }
                models
            }
            "classifier" => classifier_models(provider)
                .into_iter()
                .map(|model| {
                    serde_json::to_value(model)
                        .map(|value| Self::model_json(value, "classifier"))
                        .map_err(|error| error.to_string())
                })
                .collect::<Result<Vec<_>, _>>()?,
            "image" => image_models(provider)
                .into_iter()
                .map(|model| {
                    serde_json::to_value(model)
                        .map(|value| Self::model_json(value, "image"))
                        .map_err(|error| error.to_string())
                })
                .collect::<Result<Vec<_>, _>>()?,
            _ => unreachable!(),
        };
        Ok(Value::Array(models))
    }

    fn model_of_type(
        &self,
        model_type: &str,
        provider: &str,
        id: &str,
    ) -> Result<Option<Value>, String> {
        let model = match model_type {
            "chat" => self
                .config
                .chat_models(provider)
                .map_err(|error| format!("{error:#}"))?
                .into_iter()
                .find(|model| model.id == id)
                .map(|model| {
                    model
                        .to_pi_model_value()
                        .map(|value| Self::model_json(value, "chat"))
                        .map_err(|error| error.to_string())
                })
                .transpose()?,
            "classifier" => classifier_models(Some(provider))
                .into_iter()
                .find(|model| model.id == id)
                .map(|model| {
                    serde_json::to_value(model)
                        .map(|value| Self::model_json(value, "classifier"))
                        .map_err(|error| error.to_string())
                })
                .transpose()?,
            "image" => image_models(Some(provider))
                .into_iter()
                .find(|model| model.id == id)
                .map(|model| {
                    serde_json::to_value(model)
                        .map(|value| Self::model_json(value, "image"))
                        .map_err(|error| error.to_string())
                })
                .transpose()?,
            _ => unreachable!(),
        };
        Ok(model)
    }

    async fn available_of_type(
        &self,
        model_type: &str,
        provider: Option<&str>,
    ) -> Result<Value, String> {
        match model_type {
            "chat" => {
                let filter = match provider {
                    Some(provider) => match self
                        .config
                        .provider_kind(provider)
                        .map_err(|error| format!("{error:#}"))?
                    {
                        Some(provider) => Some(provider),
                        None => return Ok(Value::Array(Vec::new())),
                    },
                    None => None,
                };
                let active = provider == Some(self.active_provider.as_str());
                let explicit_key = active.then(|| self.active_api_key.clone()).flatten();
                let base_url = active.then_some(self.active_base_url.as_deref()).flatten();
                let mut configured = configured_chat_models_with_config(
                    filter,
                    None,
                    explicit_key,
                    base_url,
                    Some(self.config.as_ref()),
                )
                .await
                .map_err(|error| format!("{error:#}"))?;
                if provider.is_none()
                    && (self.active_api_key.is_some() || self.active_base_url.is_some())
                    && let Ok(extra) = configured_chat_models_with_config(
                        Some(self.active_kind.clone()),
                        None,
                        self.active_api_key.clone(),
                        self.active_base_url.as_deref(),
                        Some(self.config.as_ref()),
                    )
                    .await
                    && let Some(entry) = extra
                        .into_iter()
                        .find(|entry| entry.provider.id() == self.active_provider)
                {
                    if let Some(existing) = configured
                        .iter_mut()
                        .find(|existing| existing.provider.id() == self.active_provider)
                    {
                        *existing = entry;
                    } else {
                        configured.push(entry);
                    }
                }
                let models = configured
                    .into_iter()
                    .flat_map(|provider| provider.models)
                    .map(|model| {
                        model
                            .to_pi_model_value()
                            .map(|value| Self::model_json(value, "chat"))
                            .map_err(|error| error.to_string())
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Value::Array(models))
            }
            "classifier" | "image" => {
                let providers = provider
                    .map_or_else(|| self.provider_ids(), |provider| vec![provider.to_owned()]);
                let mut models = Vec::new();
                for provider in providers {
                    let Some(spec) = provider_spec(&provider) else {
                        continue;
                    };
                    let apis = if model_type == "classifier" {
                        spec.classifier_apis
                    } else {
                        spec.image_apis
                    };
                    if apis.is_empty() {
                        continue;
                    }
                    let Some(kind) = self
                        .config
                        .provider_kind(&provider)
                        .map_err(|error| format!("{error:#}"))?
                    else {
                        continue;
                    };
                    let auth = self.resolve_auth(&provider, kind).await?;
                    if !auth.configured {
                        continue;
                    }
                    if model_type == "classifier" {
                        for model in classifier_models(Some(&provider)) {
                            if apis.contains(&model.api.as_str()) {
                                models.push(Self::model_json(
                                    serde_json::to_value(model)
                                        .map_err(|error| error.to_string())?,
                                    "classifier",
                                ));
                            }
                        }
                    } else {
                        for model in image_models(Some(&provider)) {
                            if apis.contains(&model.api.as_str()) {
                                models.push(Self::model_json(
                                    serde_json::to_value(model)
                                        .map_err(|error| error.to_string())?,
                                    "image",
                                ));
                            }
                        }
                    }
                }
                Ok(Value::Array(models))
            }
            _ => unreachable!(),
        }
    }

    fn validate_classifier_context(value: &Value) -> Result<(), String> {
        let context = value.as_object().ok_or_else(|| {
            "models.classify() expects a context object as its second argument".to_owned()
        })?;
        let state = context
            .get("state")
            .ok_or_else(|| "models.classify() context.state must be an object".to_owned())?;
        if !state.is_object() {
            return Err("models.classify() context.state must be an object".to_owned());
        }
        if let Some(images) = context.get("images") {
            let images = images
                .as_array()
                .ok_or_else(|| "models.classify() context.images must be an array".to_owned())?;
            for (index, image) in images.iter().enumerate() {
                let valid = image
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| kind == "image")
                    && image.get("data").and_then(Value::as_str).is_some()
                    && image.get("mimeType").and_then(Value::as_str).is_some();
                if !valid {
                    return Err(format!(
                        "models.classify() context.images[{index}] must be an image block {{ type: \"image\", data, mimeType }}"
                    ));
                }
            }
        }
        let questions = context
            .get("questions")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                "models.classify() context.questions must map question IDs to questions".to_owned()
            })?;
        if questions.is_empty() {
            return Err(
                "models.classify() context.questions must map question IDs to questions".to_owned(),
            );
        }
        for (id, question) in questions {
            let at = format!("context.questions.{id}");
            let question = question
                .as_object()
                .ok_or_else(|| format!("models.classify() {at} must be a question object"))?;
            if !question.get("instructions").is_some_and(Value::is_string) {
                return Err(format!(
                    "models.classify() {at}.instructions must be a string"
                ));
            }
            match question.get("type").and_then(Value::as_str) {
                Some("choice") => {
                    let Some(criteria) = question.get("criteria").and_then(Value::as_object) else {
                        return Err(format!(
                            "models.classify() {at} is a \"choice\" question, so criteria must map each label to its meaning"
                        ));
                    };
                    if !criteria.values().all(Value::is_string) {
                        return Err(format!(
                            "models.classify() {at} is a \"choice\" question, so criteria must map each label to its meaning"
                        ));
                    }
                }
                Some("score") => {
                    let Some(criteria) = question.get("criteria").and_then(Value::as_array) else {
                        return Err(format!(
                            "models.classify() {at} is a \"score\" question, so criteria must list the levels as strings, lowest first"
                        ));
                    };
                    if criteria.is_empty() || !criteria.iter().all(Value::is_string) {
                        return Err(format!(
                            "models.classify() {at} is a \"score\" question, so criteria must list the levels as strings, lowest first"
                        ));
                    }
                }
                Some("bool") => {
                    let valid = question.get("criteria").is_some_and(|criteria| {
                        criteria.get("true").is_some_and(Value::is_string)
                            && criteria.get("false").is_some_and(Value::is_string)
                    });
                    if !valid {
                        return Err(format!(
                            "models.classify() {at} is a \"bool\" question, so criteria must be {{ true: string, false: string }}"
                        ));
                    }
                }
                Some(other) => {
                    return Err(format!(
                        "models.classify() {at}.type must be \"choice\", \"score\", or \"bool\", got {other:?}"
                    ));
                }
                None => {
                    return Err(format!(
                        "models.classify() {at}.type must be \"choice\", \"score\", or \"bool\""
                    ));
                }
            }
        }
        Ok(())
    }

    fn validate_images_context(value: &Value) -> Result<(), String> {
        let context = value.as_object().ok_or_else(|| {
            "models.generateImages() expects a context object as its second argument".to_owned()
        })?;
        let input = context
            .get("input")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                "models.generateImages() context.input must be a non-empty array of blocks"
                    .to_owned()
            })?;
        if input.is_empty() {
            return Err(
                "models.generateImages() context.input must be a non-empty array of blocks"
                    .to_owned(),
            );
        }
        for (index, block) in input.iter().enumerate() {
            let valid = match block.get("type").and_then(Value::as_str) {
                Some("text") => block.get("text").is_some_and(Value::is_string),
                Some("image") => {
                    block.get("data").is_some_and(Value::is_string)
                        && block.get("mimeType").is_some_and(Value::is_string)
                }
                _ => false,
            };
            if !valid {
                return Err(format!(
                    "models.generateImages() context.input[{index}] must be a text or image block"
                ));
            }
        }
        Ok(())
    }

    fn model_ref(value: &Value) -> Result<(&str, &str), String> {
        let object = value
            .as_object()
            .ok_or_else(|| "model must be an object with provider and id".to_owned())?;
        let provider = object
            .get("provider")
            .and_then(Value::as_str)
            .ok_or_else(|| "model.provider must be a string".to_owned())?;
        let id = object
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| "model.id must be a string".to_owned())?;
        Ok((provider, id))
    }

    async fn classify_model(&self, model: &Value, context: &Value) -> Result<Value, String> {
        let (provider, id) = Self::model_ref(model)?;
        let model = classifier_models(Some(provider))
            .into_iter()
            .find(|model| model.id == id)
            .ok_or_else(|| {
                let actual = if self
                    .config
                    .chat_models(provider)
                    .ok()
                    .is_some_and(|models| models.iter().any(|model| model.id == id))
                {
                    Some("chat")
                } else if image_models(Some(provider))
                    .into_iter()
                    .any(|model| model.id == id)
                {
                    Some("image")
                } else {
                    None
                };
                match actual {
                    Some(actual) => {
                        format!("\"{provider}/{id}\" is a {actual} model, not a classifier model.")
                    }
                    None => format!("Unknown classifier model \"{provider}/{id}\"."),
                }
            })?;
        let spec =
            provider_spec(provider).ok_or_else(|| format!("Unknown provider: {provider}"))?;
        if !spec.classifier_apis.contains(&model.api.as_str()) {
            return Err(format!(
                "Provider {provider} does not support classifier model {id}"
            ));
        }
        let kind = self
            .config
            .provider_kind(provider)
            .map_err(|error| format!("{error:#}"))?
            .ok_or_else(|| format!("Unknown provider: {provider}"))?;
        let auth = self.resolve_auth(provider, kind).await?;
        if !auth.configured {
            return Err(format!("Provider is not configured: {provider}"));
        }
        Self::validate_classifier_context(context)?;
        let context: ClassifierContext = serde_json::from_value(context.clone())
            .map_err(|error| format!("models.classify() invalid context: {error}"))?;
        let signal = ClassifierSignal::new();
        let options = ClassifierOptions {
            api_key: Some(auth.api_key),
            env: auth.request_options.env.unwrap_or_default(),
            headers: auth.request_options.headers.unwrap_or_default(),
            timeout: auth.request_options.timeout_ms.map(Duration::from_millis),
            max_retries: auth.request_options.max_retries,
            max_retry_delay: auth
                .request_options
                .max_retry_delay_ms
                .map(Duration::from_millis),
            temperature: auth.request_options.temperature,
            signal: Some(signal.clone()),
            ..ClassifierOptions::default()
        };
        let _permit = self
            .semaphore
            .acquire()
            .await
            .map_err(|error| error.to_string())?;
        let classify = classify(&model, &context, &options);
        tokio::pin!(classify);
        let result = tokio::select! {
            biased;
            _ = self.cancellation.cancelled() => {
                signal.abort();
                classify.await
            }
            result = &mut classify => result,
        };
        serde_json::to_value(result).map_err(|error| error.to_string())
    }

    async fn generate_images_model(
        &self,
        model: &Value,
        context: &Value,
        options: Option<&Value>,
    ) -> Result<Value, String> {
        let (provider, id) = Self::model_ref(model)?;
        let model = image_models(Some(provider))
            .into_iter()
            .find(|model| model.id == id)
            .ok_or_else(|| {
                let actual = if self
                    .config
                    .chat_models(provider)
                    .ok()
                    .is_some_and(|models| models.iter().any(|model| model.id == id))
                {
                    Some("chat")
                } else if classifier_models(Some(provider))
                    .into_iter()
                    .any(|model| model.id == id)
                {
                    Some("classifier")
                } else {
                    None
                };
                match actual {
                    Some(actual) => {
                        format!("\"{provider}/{id}\" is a {actual} model, not an image model.")
                    }
                    None => format!("Unknown image model \"{provider}/{id}\"."),
                }
            })?;
        let spec =
            provider_spec(provider).ok_or_else(|| format!("Unknown provider: {provider}"))?;
        if !spec.image_apis.contains(&model.api.as_str()) {
            return Err(format!(
                "Provider {provider} does not support image model {id}"
            ));
        }
        let kind = self
            .config
            .provider_kind(provider)
            .map_err(|error| format!("{error:#}"))?
            .ok_or_else(|| format!("Unknown provider: {provider}"))?;
        let auth = self.resolve_auth(provider, kind).await?;
        if !auth.configured {
            return Err(format!("Provider is not configured: {provider}"));
        }
        Self::validate_images_context(context)?;
        let (aspect_ratio, size) = Self::parse_generate_images_options(options)?;
        let context: ImagesContext = serde_json::from_value(context.clone())
            .map_err(|error| format!("models.generateImages() invalid context: {error}"))?;
        let options = ImagesOptions {
            api_key: Some(auth.api_key),
            env: auth.request_options.env,
            headers: auth.request_options.headers.unwrap_or_default(),
            timeout: auth.request_options.timeout_ms.map(Duration::from_millis),
            max_retries: auth.request_options.max_retries,
            max_retry_delay: auth
                .request_options
                .max_retry_delay_ms
                .map(Duration::from_millis),
            aspect_ratio,
            size,
            cancellation: Some(self.cancellation.clone()),
            ..ImagesOptions::default()
        };
        let _permit = self
            .semaphore
            .acquire()
            .await
            .map_err(|error| error.to_string())?;
        let result =
            crate::images::generate_images_with_pi_credentials(&model, &context, &options).await;
        serde_json::to_value(result).map_err(|error| error.to_string())
    }

    fn parse_generate_images_options(
        options: Option<&Value>,
    ) -> Result<(Option<String>, Option<String>), String> {
        let Some(options) = options.filter(|value| !value.is_null()) else {
            return Ok((None, None));
        };
        let object = options.as_object().ok_or_else(|| {
            "models.generateImages() options must be an object when provided".to_owned()
        })?;
        let parse_string = |key: &str| -> Result<Option<String>, String> {
            match object.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(value)) if !value.trim().is_empty() => Ok(Some(value.clone())),
                Some(_) => Err(format!(
                    "models.generateImages() options.{key} must be a non-empty string"
                )),
            }
        };
        Ok((parse_string("aspectRatio")?, parse_string("size")?))
    }

    pub(super) async fn handle(
        &self,
        operation: &str,
        arguments: &Value,
    ) -> Result<ModelCallOutcome, String> {
        let arguments = arguments
            .as_array()
            .ok_or_else(|| "model arguments must be an array".to_owned())?;
        match operation {
            "getModelsOfType" => {
                let model_type = Self::model_type(arguments.first())?;
                let provider = Self::optional_provider(arguments.get(1))?;
                Ok(ModelCallOutcome::ok(
                    self.models_of_type(model_type, provider)?,
                ))
            }
            "getAvailableOfType" => {
                let model_type = Self::model_type(arguments.first())?;
                let provider = Self::optional_provider(arguments.get(1))?;
                Ok(ModelCallOutcome::ok(
                    self.available_of_type(model_type, provider).await?,
                ))
            }
            "getModelOfType" => {
                let model_type = Self::model_type(arguments.first())?;
                let provider = arguments.get(1).and_then(Value::as_str).ok_or_else(|| {
                    "models.getModelOfType(type, provider, id) expects three strings".to_owned()
                })?;
                let id = arguments.get(2).and_then(Value::as_str).ok_or_else(|| {
                    "models.getModelOfType(type, provider, id) expects three strings".to_owned()
                })?;
                let value = self.model_of_type(model_type, provider, id)?;
                Ok(ModelCallOutcome {
                    reply: BridgeReply {
                        ok: true,
                        value,
                        error: None,
                    },
                    status: "ok",
                    error: None,
                    cost: None,
                    usage: None,
                })
            }
            "classify" => {
                let model = arguments
                    .first()
                    .ok_or_else(|| "models.classify() expects a model".to_owned())?;
                let context = arguments
                    .get(1)
                    .ok_or_else(|| "models.classify() expects a context".to_owned())?;
                Ok(ModelCallOutcome::model_result(
                    self.classify_model(model, context).await?,
                ))
            }
            "generateImages" => {
                let model = arguments
                    .first()
                    .ok_or_else(|| "models.generateImages() expects a model".to_owned())?;
                let context = arguments
                    .get(1)
                    .ok_or_else(|| "models.generateImages() expects a context".to_owned())?;
                let options = arguments.get(2);
                Ok(ModelCallOutcome::model_result(
                    self.generate_images_model(model, context, options).await?,
                ))
            }
            _ => Err(format!("unknown model operation {operation:?}")),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_script(
    code: String,
    workflow: bool,
    manifest: Vec<ToolManifestEntry>,
    codemode_store_json: String,
    sender: mpsc::Sender<NestedToolCall>,
    model_sender: mpsc::Sender<ModelCall>,
    output_sender: mpsc::UnboundedSender<String>,
    pending_calls: Arc<AtomicUsize>,
    call_ids: Arc<AtomicUsize>,
    started: Arc<AtomicBool>,
    last_activity: Arc<AtomicU64>,
    activity_epoch: StdInstant,
    cancellation: CancellationToken,
    deadline: Option<TokioInstant>,
    runtime_stopped: Arc<AtomicBool>,
    mut stop_receiver: oneshot::Receiver<()>,
) -> std::result::Result<String, ScriptFailure> {
    let runtime = AsyncRuntime::new()
        .map_err(|error| ScriptFailure::Sandbox(format!("create QuickJS runtime: {error}")))?;
    runtime.set_memory_limit(MAX_MEMORY_BYTES).await;
    runtime.set_max_stack_size(MAX_STACK_BYTES).await;
    let std_deadline = deadline.map(TokioInstant::into_std);
    let sync_limit = sync_cpu_limit();
    let bridge_activity_gen = Arc::new(AtomicU64::new(0));
    let sync_timed_out = Arc::new(AtomicBool::new(false));
    let last_activity_for_interrupt = Arc::clone(&last_activity);
    let bridge_activity_for_interrupt = Arc::clone(&bridge_activity_gen);
    let sync_timed_out_for_interrupt = Arc::clone(&sync_timed_out);
    let cancellation_for_interrupt = cancellation.clone();
    let runtime_stopped_for_interrupt = Arc::clone(&runtime_stopped);
    let mut burst_start: Option<StdInstant> = None;
    let mut seen_bridge_gen = 0_u64;
    runtime
        .set_interrupt_handler(Some(Box::new(move || {
            let now = StdInstant::now();
            let current_gen = bridge_activity_for_interrupt.load(Ordering::Acquire);
            if current_gen != seen_bridge_gen {
                seen_bridge_gen = current_gen;
                burst_start = Some(now);
            }
            let start = *burst_start.get_or_insert(now);
            if now.duration_since(start) >= sync_limit {
                sync_timed_out_for_interrupt.store(true, Ordering::Release);
                return true;
            }
            let should_stop = cancellation_for_interrupt.is_cancelled()
                || runtime_stopped_for_interrupt.load(Ordering::Acquire)
                || std_deadline.is_some_and(|deadline| now >= deadline);
            if !should_stop {
                last_activity_for_interrupt.store(
                    activity_epoch
                        .elapsed()
                        .as_millis()
                        .min(u128::from(u64::MAX)) as u64,
                    Ordering::Release,
                );
            }
            should_stop
        })))
        .await;
    let context = AsyncContext::full(&runtime).await.map_err(|error| {
        ScriptFailure::Sandbox(format!("create isolated QuickJS context: {error}"))
    })?;
    let discovery_tools = Arc::new(
        manifest
            .iter()
            .map(ToolSearchEntry::from)
            .collect::<Vec<_>>(),
    );
    let manifest_json = serde_json::to_string(&manifest).map_err(|error| {
        ScriptFailure::Sandbox(format!("serialize built-in tool list: {error}"))
    })?;
    let store_json_literal = serde_json::to_string(&codemode_store_json).map_err(|error| {
        ScriptFailure::Sandbox(format!("serialize CodeMode store for JavaScript: {error}"))
    })?;
    let code_literal = serde_json::to_string(&code)
        .map_err(|error| ScriptFailure::Sandbox(format!("serialize CodeMode source: {error}")))?;
    let source = runtime_source(&manifest_json, &store_json_literal, &code_literal, workflow);

    let tool_bridge_gen = Arc::clone(&bridge_activity_gen);
    let model_bridge_gen = Arc::clone(&bridge_activity_gen);
    let outcome = context
        .async_with(async move |ctx| {
            let output_sender = output_sender.clone();
            let output_bridge = Function::new(ctx.clone(), move |output: String| {
                output_sender.send(output).is_ok()
            })
            .map_err(|error| ScriptFailure::Sandbox(format!("create output bridge: {error}")))?;
            let model_pending_calls = Arc::clone(&pending_calls);
            let bridge = Function::new(
                ctx.clone(),
                Async(move |name: String, arguments_json: String| {
                    invoke_tool(
                        name,
                        arguments_json,
                        sender.clone(),
                        Arc::clone(&pending_calls),
                        Arc::clone(&call_ids),
                        Arc::clone(&tool_bridge_gen),
                    )
                }),
            )
            .map_err(|error| ScriptFailure::Sandbox(format!("create tool bridge: {error}")))?;
            let model_bridge = Function::new(
                ctx.clone(),
                Async(move |operation: String, arguments_json: String| {
                    invoke_model(
                        operation,
                        arguments_json,
                        model_sender.clone(),
                        Arc::clone(&model_pending_calls),
                        Arc::clone(&model_bridge_gen),
                    )
                }),
            )
            .map_err(|error| ScriptFailure::Sandbox(format!("create model bridge: {error}")))?;
            let started_bridge = Function::new(ctx.clone(), move || {
                started.store(true, Ordering::Release);
            })
            .map_err(|error| ScriptFailure::Sandbox(format!("create start bridge: {error}")))?;
            let discovery_tools = Arc::clone(&discovery_tools);
            let discovery = Function::new(
                ctx.clone(),
                move |operation: String, arguments_json: String| {
                    encode_discovery_response(
                        &operation,
                        &arguments_json,
                        discovery_tools.as_slice(),
                    )
                },
            )
            .map_err(|error| ScriptFailure::Sandbox(format!("create discovery bridge: {error}")))?;
            ctx.globals()
                .set("__vanoraCodeModeOutput", output_bridge)
                .map_err(|error| {
                    ScriptFailure::Sandbox(format!("install output bridge: {error}"))
                })?;
            ctx.globals()
                .set("__vanoraCodeModeBridge", bridge)
                .map_err(|error| ScriptFailure::Sandbox(format!("install tool bridge: {error}")))?;
            ctx.globals()
                .set("__vanoraCodeModeDiscovery", discovery)
                .map_err(|error| {
                    ScriptFailure::Sandbox(format!("install discovery bridge: {error}"))
                })?;
            ctx.globals()
                .set("__vanoraCodeModeModels", model_bridge)
                .map_err(|error| {
                    ScriptFailure::Sandbox(format!("install model bridge: {error}"))
                })?;
            ctx.globals()
                .set("__vanoraCodeModeStarted", started_bridge)
                .map_err(|error| {
                    ScriptFailure::Sandbox(format!("install start bridge: {error}"))
                })?;
            let promise = ctx
                .eval_promise(source)
                .map_err(|error| ScriptFailure::Script(error.to_string()))?;
            let outer = tokio::select! {
                biased;
                result = promise.into_future::<rquickjs::Value>() => {
                    result
                        .catch(&ctx)
                        .map_err(|error| ScriptFailure::Script(error.throw(&ctx).to_string()))
                },
                _ = &mut stop_receiver => Err(ScriptFailure::Aborted),
            }?;
            // QuickJS's async eval wraps the completion value in
            // `{ value: ... }`, and the prelude is an async IIFE, so that
            // property is itself a promise.
            let wrapped = outer.as_object().and_then(|object| {
                object
                    .get::<_, Option<rquickjs::Value>>("value")
                    .ok()
                    .flatten()
            });
            let value = wrapped.unwrap_or(outer);
            if value.is_promise() {
                let promise = value.into_promise().ok_or_else(|| {
                    ScriptFailure::Sandbox("script result promise disappeared".to_owned())
                })?;
                let value = tokio::select! {
                    biased;
                    result = promise.into_future::<rquickjs::Value>() => {
                        result
                            .catch(&ctx)
                            .map_err(|error| ScriptFailure::Script(error.throw(&ctx).to_string()))
                    },
                    _ = &mut stop_receiver => Err(ScriptFailure::Aborted),
                }?;
                value
                    .get::<String>()
                    .map_err(|error| ScriptFailure::Script(error.to_string()))
            } else {
                value
                    .get::<String>()
                    .map_err(|error| ScriptFailure::Script(error.to_string()))
            }
        })
        .await;

    match outcome {
        Ok(value) => Ok(value),
        Err(ScriptFailure::Script(_)) if sync_timed_out.load(Ordering::Acquire) => {
            Err(ScriptFailure::Timeout)
        }
        Err(ScriptFailure::Script(_))
            if std_deadline.is_some_and(|deadline| StdInstant::now() >= deadline) =>
        {
            Err(ScriptFailure::Timeout)
        }
        Err(ScriptFailure::Script(_)) if cancellation.is_cancelled() => Err(ScriptFailure::Aborted),
        Err(other) => Err(other),
    }
}

async fn invoke_tool(
    name: String,
    arguments_json: String,
    sender: mpsc::Sender<NestedToolCall>,
    pending_calls: Arc<AtomicUsize>,
    call_ids: Arc<AtomicUsize>,
    bridge_activity_gen: Arc<AtomicU64>,
) -> rquickjs::Result<String> {
    let input = match serde_json::from_str::<Value>(&arguments_json) {
        Ok(Value::Object(input)) => Value::Object(input),
        Ok(_) => {
            return Ok(encode_bridge_reply(BridgeReply {
                ok: false,
                value: None,
                error: Some("nested tool arguments must be a JSON object".to_owned()),
            }));
        }
        Err(error) => {
            return Ok(encode_bridge_reply(BridgeReply {
                ok: false,
                value: None,
                error: Some(format!("nested tool arguments are not valid JSON: {error}")),
            }));
        }
    };

    let _pending = PendingCallGuard::new(pending_calls);
    let (reply, result) = oneshot::channel();
    let call_number = call_ids.fetch_add(1, Ordering::AcqRel) + 1;
    let nested = NestedToolCall {
        id: format!("codemode-{call_number}"),
        name,
        input,
        reply,
    };
    if sender.send(nested).await.is_err() {
        return Ok(encode_bridge_reply(BridgeReply {
            ok: false,
            value: None,
            error: Some("nested tool dispatcher is no longer available".to_owned()),
        }));
    }
    let reply = result.await.unwrap_or_else(|_| BridgeReply {
        ok: false,
        value: None,
        error: Some("nested tool call was cancelled".to_owned()),
    });
    bridge_activity_gen.fetch_add(1, Ordering::AcqRel);
    Ok(encode_bridge_reply(reply))
}

async fn invoke_model(
    operation: String,
    arguments_json: String,
    sender: mpsc::Sender<ModelCall>,
    pending_calls: Arc<AtomicUsize>,
    bridge_activity_gen: Arc<AtomicU64>,
) -> rquickjs::Result<String> {
    let arguments = serde_json::from_str::<Value>(&arguments_json).unwrap_or(Value::Null);
    let _pending = PendingCallGuard::new(pending_calls);
    let (reply, result) = oneshot::channel();
    let call = ModelCall {
        operation,
        arguments,
        reply,
    };
    if sender.send(call).await.is_err() {
        return Ok(encode_bridge_reply(BridgeReply {
            ok: false,
            value: None,
            error: Some("model dispatcher is no longer available".to_owned()),
        }));
    }
    let reply = result.await.unwrap_or_else(|_| BridgeReply {
        ok: false,
        value: None,
        error: Some("model call was cancelled".to_owned()),
    });
    bridge_activity_gen.fetch_add(1, Ordering::AcqRel);
    Ok(encode_bridge_reply(reply))
}

fn encode_bridge_reply(reply: BridgeReply) -> String {
    serde_json::to_string(&reply).unwrap_or_else(|_| {
        r#"{"ok":false,"error":"could not encode nested tool result"}"#.to_owned()
    })
}

pub(super) fn stop_runtime(
    runtime_stopped: &AtomicBool,
    stop_sender: &mut Option<oneshot::Sender<()>>,
) {
    runtime_stopped.store(true, Ordering::Release);
    if let Some(sender) = stop_sender.take() {
        let _ = sender.send(());
    }
}

fn runtime_source(
    manifest_json: &str,
    store_json_literal: &str,
    code: &str,
    workflow: bool,
) -> String {
    let max_store_value_chars = MAX_STORE_VALUE_CHARS.to_string();
    let max_store_total_chars = MAX_STORE_TOTAL_CHARS.to_string();
    let max_output_chars = MAX_OUTPUT_CHARS.to_string();
    let max_output_items = MAX_OUTPUT_ITEMS.to_string();
    render_prelude(
        PRELUDE_SOURCE,
        &[
            ("__VANORA_MANIFEST__", manifest_json),
            ("__VANORA_STORE__", store_json_literal),
            ("__VANORA_CODE__", code),
            (
                "__VANORA_WORKFLOW__",
                if workflow { "true" } else { "false" },
            ),
            ("__VANORA_MAX_STORE_VALUE_CHARS__", &max_store_value_chars),
            ("__VANORA_MAX_STORE_TOTAL_CHARS__", &max_store_total_chars),
            ("__VANORA_MAX_OUTPUT_CHARS__", &max_output_chars),
            ("__VANORA_MAX_OUTPUT_ITEMS__", &max_output_items),
        ],
    )
}

fn render_prelude(template: &str, replacements: &[(&str, &str)]) -> String {
    let mut output = String::with_capacity(template.len());
    let mut rest = template;
    loop {
        let next = replacements
            .iter()
            .filter_map(|(key, value)| rest.find(key).map(|index| (index, *key, *value)))
            .min_by_key(|(index, _, _)| *index);
        let Some((index, key, value)) = next else {
            output.push_str(rest);
            break;
        };
        output.push_str(&rest[..index]);
        output.push_str(value);
        rest = &rest[index + key.len()..];
    }
    output
}
