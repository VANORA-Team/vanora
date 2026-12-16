//! CodeMode `models` namespace runtime: classifier and image generation host calls.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::Duration,
};

use futures_util::future::BoxFuture;
use serde_json::Value;
use tokio::sync::{Semaphore, oneshot};

use crate::runtime::{
    CancellationToken, ClassifierContext, ClassifierOptions, ModelConfig, ProviderKind,
    ProviderRequestOptions, ProviderUsage, ProviderUsageCost, SubagentConfig,
    classifier::ClassifierSignal,
    classify,
    images::{ImagesContext, ImagesOptions},
    js_sandbox::output::BridgeReply,
    model_catalog::{classifier_models, image_models},
    provider::{
        VANORA_PROVIDER_ID, all_providers, configured_chat_models_with_config, provider_spec,
        resolve_provider_auth, vanora_image_models,
    },
};

const MAX_CONCURRENT_MODEL_CALLS: usize = 4;

pub(super) type ModelCallFuture<'a> = BoxFuture<
    'a,
    (
        Option<usize>,
        oneshot::Sender<BridgeReply>,
        ModelCallOutcome,
    ),
>;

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
        cache_read_unreported: usage["cacheReadUnreported"] == true
            || !usage["cacheRead"].is_number(),
        cache_write_unreported: usage["cacheWriteUnreported"] == true
            || !usage["cacheWrite"].is_number(),
        reasoning_tokens: usage_optional_u64(usage.get("reasoning")),
        total_tokens: usage_u64(usage.get("totalTokens")),
    })
}

pub(super) fn merge_provider_usage(
    current: Option<ProviderUsage>,
    next: ProviderUsage,
) -> ProviderUsage {
    let mut current = current.unwrap_or_default();
    current.cache_read_unreported |= next.cache_read_unreported;
    current.cache_write_unreported |= next.cache_write_unreported;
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

pub(super) fn model_args_preview(arguments: &Value) -> String {
    let Some(model) = arguments.as_array().and_then(|arguments| arguments.first()) else {
        return String::new();
    };
    let provider = model
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let id = model.get("id").and_then(Value::as_str).unwrap_or_default();
    if provider.is_empty() && id.is_empty() {
        String::new()
    } else {
        format!("{provider}/{id}")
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
    ) -> Result<crate::runtime::provider::ResolvedProviderAuth, String> {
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
        // The session's generic key and request headers belong to its active provider.
        // A nested model on a different provider resolves its own scoped credentials.
        let mut auth = resolve_provider_auth(kind, explicit_key, base_url, active)
            .await
            .map_err(|error| format!("{error:#}"))?;
        if active && let Some(env) = &self.request_options.env {
            auth.request_options
                .env
                .get_or_insert_with(BTreeMap::new)
                .extend(env.clone());
        }
        if active && let Some(headers) = &self.request_options.headers {
            let target = auth
                .request_options
                .headers
                .get_or_insert_with(BTreeMap::new);
            target.extend(headers.clone());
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
                "Unknown model type {other:?}. Supported types are \"chat\", \"image\", and \"classifier\"."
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
                        let images = if provider == VANORA_PROVIDER_ID {
                            vanora_image_models(Some(&auth.api_key))
                        } else {
                            image_models(Some(&provider))
                        };
                        for model in images {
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
            session_id: self.request_options.session_id.clone(),
            env: auth.request_options.env.unwrap_or_default(),
            headers: auth.request_options.headers.unwrap_or_default(),
            timeout: auth.request_options.timeout_ms.map(Duration::from_millis),
            max_retries: auth.request_options.max_retries,
            max_retry_delay: auth
                .request_options
                .max_retry_delay_ms
                .map(Duration::from_millis),
            temperature: auth.request_options.temperature,
            http_transport: self.request_options.http_transport.clone(),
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
        let kind = self
            .config
            .provider_kind(provider)
            .map_err(|error| format!("{error:#}"))?
            .ok_or_else(|| format!("Unknown provider: {provider}"))?;
        let auth = self.resolve_auth(provider, kind).await?;
        if !auth.configured {
            return Err(format!("Provider is not configured: {provider}"));
        }
        let images = if provider == VANORA_PROVIDER_ID {
            vanora_image_models(Some(&auth.api_key))
        } else {
            image_models(Some(provider))
        };
        let model = images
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
        Self::validate_images_context(context)?;
        let (aspect_ratio, size) = Self::parse_generate_images_options(options)?;
        let quality = options
            .and_then(|opts| opts["quality"].as_str())
            .map(str::to_owned);
        let context: ImagesContext = serde_json::from_value(context.clone())
            .map_err(|error| format!("models.generateImages() invalid context: {error}"))?;
        let options = ImagesOptions {
            api_key: Some(auth.api_key),
            session_id: self.request_options.session_id.clone(),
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
            quality,
            cancellation: Some(self.cancellation.clone()),
            ..ImagesOptions::default()
        };
        let _permit = self
            .semaphore
            .acquire()
            .await
            .map_err(|error| error.to_string())?;
        let result =
            crate::runtime::images::generate_images_with_pi_credentials(&model, &context, &options)
                .await;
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::runtime::{
        RuntimeProviderOverrides,
        classifier::test_support::{MockResponse, MockTransport},
        session_tree::branch_navigation_tests::run_config,
    };

    // Adapter tests supply their own credentials. Exercise a nested call from a different
    // active provider to catch accidental reuse of the session's authorization headers.
    #[tokio::test]
    async fn nested_decision_uses_its_own_credentials_and_the_current_session_id() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = SubagentConfig::from_run_config(&run_config(directory.path()));
        let transport = MockTransport::with_responses(vec![MockResponse::json(&json!({
            "answers":{"keep":{"type":"bool","probability":0.8}}
        }))]);
        config.request_options.http_transport = Some(transport.clone());
        config.request_options.session_id = Some("nested-session".into());
        config.request_options.headers = Some(BTreeMap::from([
            ("authorization".into(), Some("Bearer active".into())),
            ("x-private".into(), Some("active-only".into())),
        ]));
        config.provider_overrides.insert(
            "radius".into(),
            RuntimeProviderOverrides {
                api_key: Some("nested".into()),
                ..Default::default()
            },
        );
        let runtime = CodeModeModelRuntime::new(&CancellationToken::new(), &config);
        let model = classifier_models(Some("radius"))
            .into_iter()
            .find(|model| model.api.as_str() == "pi-decision")
            .expect("Radius decision model");
        let outcome = runtime
            .handle(
                "classify",
                &json!([
                    {"provider":"radius","id":model.id},
                    {"state":{},"questions":{"keep":{
                        "type":"bool","instructions":"Keep?","criteria":{"true":"yes","false":"no"}
                    }}}
                ]),
            )
            .await
            .unwrap();
        assert_eq!(outcome.status, "ok", "{:?}", outcome.error);
        let request = transport.request(0);
        assert_eq!(request.headers["authorization"], "Bearer nested");
        assert!(!request.headers.contains_key("x-private"));
        assert_eq!(
            transport.request_body(0)["options"]["sessionId"],
            "nested-session"
        );
    }
}
