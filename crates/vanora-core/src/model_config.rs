//! Pi-compatible chat provider configuration from `~/.vanora/models.json`.
//!
//! This is the Rust runtime's local provider catalog. Pi owns login; literal,
//! environment-template, and command API keys use the same value syntax as Pi.

use std::{collections::BTreeMap, env, fs, path::PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::{
    ModelCapabilities, ModelCost, ModelCostTier, ModelImageInputLimits, ModelImageResizeOptions,
    ModelInputLimits, ModelRecord, PromptCacheLifetimes, ProviderKind,
    model_catalog::{
        chat_models, replace_authoritative_dynamic_provider_models, replace_dynamic_provider_models,
    },
    provider::{ProviderApi, provider_spec},
};

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelsFile {
    #[serde(
        rename = "$schema",
        default,
        deserialize_with = "deserialize_non_null_option"
    )]
    schema: Option<String>,
    #[serde(default)]
    providers: BTreeMap<String, ModelProviderConfig>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ModelProviderConfig {
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    base_url: Option<String>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    api_key: Option<String>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    api: Option<String>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    oauth: Option<String>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    headers: Option<BTreeMap<String, String>>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    compat: Option<Value>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    auth_header: Option<bool>,
    #[serde(default)]
    models: Vec<ModelDefinition>,
    #[serde(default)]
    model_overrides: BTreeMap<String, ModelOverride>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ModelDefinition {
    id: String,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    api: Option<String>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    base_url: Option<String>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    reasoning: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    thinking_level_map: Option<BTreeMap<String, Option<String>>>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    input: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    input_limits: Option<ConfigInputLimits>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    cost: Option<ConfigCost>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    prompt_cache: Option<ConfigPromptCache>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    context_window: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    max_tokens: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    sampling_params: Option<BTreeMap<String, Value>>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    sampling_params_by_thinking_level: Option<BTreeMap<String, BTreeMap<String, Value>>>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    headers: Option<BTreeMap<String, String>>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    compat: Option<Value>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ModelOverride {
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    reasoning: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    thinking_level_map: Option<BTreeMap<String, Option<String>>>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    input: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    input_limits: Option<ConfigInputLimits>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    cost: Option<ConfigPartialCost>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    prompt_cache: Option<ConfigPromptCache>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    context_window: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    max_tokens: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    sampling_params: Option<BTreeMap<String, Value>>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    sampling_params_by_thinking_level: Option<BTreeMap<String, BTreeMap<String, Value>>>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    headers: Option<BTreeMap<String, String>>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    compat: Option<Value>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ConfigCost {
    input: f64,
    output: f64,
    cache_read: f64,
    cache_write: f64,
    #[serde(default)]
    tiers: Vec<ConfigCostTier>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ConfigPartialCost {
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    input: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    output: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    cache_read: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    cache_write: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    tiers: Option<Vec<ConfigCostTier>>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ConfigCostTier {
    input_tokens_above: u64,
    input: f64,
    output: f64,
    cache_read: f64,
    cache_write: f64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ConfigPromptCache {
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    short: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    long: Option<u64>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ConfigInputLimits {
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    max_request_bytes: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    images: Option<ConfigImageLimits>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ConfigImageLimits {
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    max_per_message: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    max_per_request: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    resize: Option<ConfigImageResize>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ConfigImageResize {
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    max_width: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    max_height: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    max_bytes: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    jpeg_quality: Option<u8>,
}

fn deserialize_non_null_option<'de, D, T>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// Parsed provider configuration. It follows Pi's provider and chat-model
/// fields; OAuth login and extension callbacks are not configured here.
#[derive(Clone, Debug, Default)]
pub struct ModelConfig {
    providers: BTreeMap<String, ModelProviderConfig>,
}

impl ModelConfig {
    /// Load Vanora's user provider file (`~/.vanora/models.json`).
    ///
    /// `VANORA_MODELS_PATH` may point to another file. Missing files mean an
    /// empty configuration; malformed files and unsupported fields are errors.
    pub fn load_default() -> Result<Self> {
        let path = env::var_os("VANORA_MODELS_PATH")
            .map(PathBuf::from)
            .or_else(|| {
                env::var_os("HOME")
                    .or_else(|| env::var_os("USERPROFILE"))
                    .map(PathBuf::from)
                    .map(|home| home.join(".vanora").join("models.json"))
            });
        Self::load(path)
    }

    /// Load one models.json file. A missing path or file yields an empty config.
    pub fn load(path: Option<PathBuf>) -> Result<Self> {
        let Some(path) = path else {
            return Ok(Self::default());
        };
        let contents = match fs::read_to_string(&path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("read model configuration {}", path.display()));
            }
        };
        let contents = contents.strip_prefix('\u{feff}').unwrap_or(&contents);
        let contents = strip_json_comments(contents);
        let file: ModelsFile = serde_json::from_str(&contents)
            .with_context(|| format!("parse model configuration {}", path.display()))?;
        let _ = file.schema;
        let config = Self {
            providers: file.providers,
        };
        config.validate()?;
        for provider_id in config.provider_ids() {
            config.provider_kind(provider_id)?;
        }
        Ok(config)
    }

    /// Provider IDs defined in the file, including overrides for built-ins.
    pub fn provider_ids(&self) -> impl Iterator<Item = &str> {
        self.providers.keys().map(String::as_str)
    }

    /// Resolve a built-in provider or synthesize one from the configured entry.
    pub fn provider_kind(&self, id: &str) -> Result<Option<ProviderKind>> {
        let Some(config) = self.providers.get(id) else {
            return Ok(id.parse::<ProviderKind>().ok());
        };
        let spec = provider_spec(id);
        let base_models = spec.map_or_else(Vec::new, |_| chat_models(id));
        let models = apply_provider_config(id, base_models, config)?;
        if spec.is_none() && models.is_empty() && config.api.is_none() {
            bail!("custom provider {id:?} without models requires a provider-level api");
        }
        if spec.is_none() && config.base_url.is_none() && models.is_empty() {
            bail!("custom provider {id:?} without models requires a provider-level baseUrl");
        }
        if spec.is_none()
            && config.base_url.is_none()
            && models.iter().any(|model| model.base_url.is_none())
        {
            bail!("custom provider {id:?} requires a provider or model baseUrl");
        }
        if spec.is_none() && config.api.is_none() && models.iter().any(|model| model.api.is_empty())
        {
            bail!("custom provider {id:?} requires a provider or model api");
        }

        if spec.is_some() {
            replace_dynamic_provider_models(id, models.clone());
        } else {
            replace_authoritative_dynamic_provider_models(id, models.clone());
        }
        let api = config.api.as_deref().map(str::parse).transpose()?;
        Ok(Some(ProviderKind::with_runtime(
            spec,
            crate::provider::ConfiguredProviderRuntime {
                id: id.to_owned(),
                name: config.name.clone(),
                base_url: config.base_url.clone(),
                api_key: config.api_key.clone(),
                api,
                headers: config.headers.clone().unwrap_or_default(),
                auth_header: config.auth_header.unwrap_or(false),
                models,
            },
        )))
    }

    /// Return configured or bundled chat models for a provider.
    pub fn chat_models(&self, id: &str) -> Result<Vec<ModelRecord>> {
        match self.provider_kind(id)? {
            Some(provider) => Ok(provider
                .configured_runtime()
                .map(|runtime| runtime.models.clone())
                .unwrap_or_else(|| chat_models(id))),
            None => Ok(Vec::new()),
        }
    }

    fn validate(&self) -> Result<()> {
        for (provider_id, config) in &self.providers {
            if config.oauth.is_some() {
                bail!(
                    "provider {provider_id:?}: models.json oauth is unsupported; configure API-key auth"
                );
            }
            if let Some(api) = &config.api {
                if api.is_empty() {
                    bail!("provider {provider_id:?}: api cannot be empty");
                }
                api.parse::<ProviderApi>().with_context(|| {
                    format!("provider {provider_id:?} has unsupported api {api:?}")
                })?;
            }
            if let Some(base_url) = &config.base_url {
                if base_url.is_empty() {
                    bail!("provider {provider_id:?}: baseUrl cannot be empty");
                }
                validate_base_url(provider_id, base_url)?;
            }
            validate_compat(provider_id, None, config.compat.as_ref())?;
            if config.name.as_ref().is_some_and(|name| name.is_empty()) {
                bail!("provider {provider_id:?}: name cannot be empty");
            }
            if config.api_key.as_ref().is_some_and(|key| key.is_empty()) {
                bail!("provider {provider_id:?}: apiKey cannot be empty");
            }
            if config.models.is_empty()
                && config.base_url.is_none()
                && config.headers.is_none()
                && config.compat.is_none()
                && config.model_overrides.is_empty()
                && config.api_key.is_none()
                && config.auth_header.is_none()
            {
                bail!("provider {provider_id:?}: models.json entry has no configuration fields");
            }
            for definition in &config.models {
                if definition.id.trim().is_empty() {
                    bail!("provider {provider_id:?} model id cannot be empty");
                }
                if let Some(api) = &definition.api {
                    if api.is_empty() {
                        bail!(
                            "provider {provider_id:?}, model {:?}: api cannot be empty",
                            definition.id
                        );
                    }
                    api.parse::<ProviderApi>().with_context(|| {
                        format!(
                            "provider {provider_id:?}, model {:?} has unsupported api {api:?}",
                            definition.id
                        )
                    })?;
                }
                if let Some(base_url) = &definition.base_url {
                    if base_url.is_empty() {
                        bail!(
                            "provider {provider_id:?}, model {:?}: baseUrl cannot be empty",
                            definition.id
                        );
                    }
                    validate_base_url(provider_id, base_url)?;
                }
                if definition.name.as_ref().is_some_and(|name| name.is_empty()) {
                    bail!(
                        "provider {provider_id:?}, model {:?}: name cannot be empty",
                        definition.id
                    );
                }
                if definition.context_window == Some(0) || definition.max_tokens == Some(0) {
                    bail!(
                        "provider {provider_id:?}, model {:?}: contextWindow and maxTokens must be positive",
                        definition.id
                    );
                }
                validate_modalities(provider_id, &definition.id, definition.input.as_deref())?;
                validate_thinking_level_map(
                    provider_id,
                    &definition.id,
                    definition.thinking_level_map.as_ref(),
                )?;
                validate_compat(
                    provider_id,
                    Some(&definition.id),
                    definition.compat.as_ref(),
                )?;
                validate_model_metadata(
                    provider_id,
                    &definition.id,
                    definition.input_limits.as_ref(),
                    definition.prompt_cache.as_ref(),
                )?;
                validate_thinking_level_params(
                    provider_id,
                    &definition.id,
                    definition.sampling_params_by_thinking_level.as_ref(),
                )?;
            }
            for model_id in config.model_overrides.keys() {
                let override_config = &config.model_overrides[model_id];
                if override_config
                    .name
                    .as_ref()
                    .is_some_and(|name| name.is_empty())
                {
                    bail!(
                        "provider {provider_id:?}, modelOverride {model_id:?}: name cannot be empty"
                    );
                }
                if override_config.context_window == Some(0)
                    || override_config.max_tokens == Some(0)
                {
                    bail!(
                        "provider {provider_id:?}, modelOverride {model_id:?}: contextWindow and maxTokens must be positive"
                    );
                }
                validate_modalities(provider_id, model_id, override_config.input.as_deref())?;
                validate_thinking_level_params(
                    provider_id,
                    model_id,
                    override_config.sampling_params_by_thinking_level.as_ref(),
                )?;
                validate_thinking_level_map(
                    provider_id,
                    model_id,
                    override_config.thinking_level_map.as_ref(),
                )?;
                validate_compat(provider_id, Some(model_id), override_config.compat.as_ref())?;
                validate_model_metadata(
                    provider_id,
                    model_id,
                    override_config.input_limits.as_ref(),
                    override_config.prompt_cache.as_ref(),
                )?;
            }
        }
        Ok(())
    }
}

fn apply_provider_config(
    provider_id: &str,
    mut models: Vec<ModelRecord>,
    config: &ModelProviderConfig,
) -> Result<Vec<ModelRecord>> {
    if config.oauth.is_some() && config.base_url.is_none() {
        bail!("provider {provider_id:?}: baseUrl is required when oauth is configured");
    }
    for model in &mut models {
        if let Some(base_url) = &config.base_url {
            model.base_url = Some(base_url.clone());
        }
        if let Some(compat) = &config.compat {
            validate_compat(provider_id, None, Some(compat))?;
            model.compat = merge_compat(model.compat.take(), Some(compat.clone()));
        }
    }
    for definition in &config.models {
        let defaults = model_defaults(
            &models,
            &definition.id,
            definition.api.as_deref().or(config.api.as_deref()),
        );
        let model = model_from_config(provider_id, definition, config, defaults)?;
        if let Some(existing) = models.iter_mut().find(|entry| entry.id == definition.id) {
            *existing = model;
        } else {
            models.push(model);
        }
    }
    for (model_id, overrides) in &config.model_overrides {
        if let Some(model) = models.iter_mut().find(|model| model.id == *model_id) {
            apply_model_override(provider_id, model, overrides)?;
        }
    }
    Ok(models)
}

fn model_defaults<'a>(
    models: &'a [ModelRecord],
    id: &str,
    api: Option<&str>,
) -> Option<&'a ModelRecord> {
    models
        .iter()
        .find(|model| model.id == id)
        .or_else(|| api.and_then(|api| models.iter().find(|model| model.api == api)))
        .or_else(|| {
            models
                .iter()
                .find(|model| model.api == "openai-completions")
        })
        .or_else(|| models.first())
}

fn model_from_config(
    provider_id: &str,
    definition: &ModelDefinition,
    provider: &ModelProviderConfig,
    defaults: Option<&ModelRecord>,
) -> Result<ModelRecord> {
    let api = definition
        .api
        .as_deref()
        .or(provider.api.as_deref())
        .or_else(|| defaults.map(|model| model.api.as_str()))
        .with_context(|| {
            format!(
                "provider {provider_id:?}, model {:?}: no api specified",
                definition.id
            )
        })?;
    let parsed_api = api.parse::<ProviderApi>()?;
    let base_url = definition
        .base_url
        .clone()
        .or_else(|| provider.base_url.clone())
        .or_else(|| defaults.and_then(|model| model.base_url.clone()));
    if base_url.is_none() {
        bail!(
            "provider {provider_id:?}, model {:?}: no baseUrl specified",
            definition.id
        );
    }
    validate_modalities(provider_id, &definition.id, definition.input.as_deref())?;
    let mut extra = BTreeMap::new();
    if let Some(params) = &definition.sampling_params {
        extra.insert(
            "samplingParams".to_owned(),
            Value::Object(params.clone().into_iter().collect::<Map<_, _>>()),
        );
    }
    if let Some(params) = &definition.sampling_params_by_thinking_level {
        extra.insert(
            "samplingParamsByThinkingLevel".to_owned(),
            serde_json::to_value(params)?,
        );
    }
    Ok(ModelRecord {
        provider: provider_id.to_owned(),
        id: definition.id.clone(),
        name: definition
            .name
            .clone()
            .unwrap_or_else(|| definition.id.clone()),
        api: parsed_api.as_str().to_owned(),
        base_url,
        context_window: definition.context_window.unwrap_or(128_000),
        max_output_tokens: definition.max_tokens.unwrap_or(16_384),
        capabilities: ModelCapabilities {
            input_modalities: definition
                .input
                .clone()
                .unwrap_or_else(|| vec!["text".to_owned()]),
            output_modalities: vec!["text".to_owned()],
            reasoning: definition.reasoning.unwrap_or(false),
            tools: None,
            structured_output: None,
        },
        cost: definition
            .cost
            .as_ref()
            .map(Into::into)
            .unwrap_or_else(zero_cost),
        thinking_level_map: definition.thinking_level_map.clone(),
        prompt_cache: definition.prompt_cache.as_ref().map(Into::into),
        input_limits: definition.input_limits.as_ref().map(Into::into),
        headers: definition.headers.clone().unwrap_or_default(),
        compat: merge_compat(provider.compat.clone(), definition.compat.clone()),
        extra,
    })
}

fn apply_model_override(
    provider_id: &str,
    model: &mut ModelRecord,
    override_config: &ModelOverride,
) -> Result<()> {
    if let Some(name) = &override_config.name {
        model.name = name.clone();
    }
    if let Some(reasoning) = override_config.reasoning {
        model.capabilities.reasoning = reasoning;
    }
    if let Some(level_map) = &override_config.thinking_level_map {
        validate_thinking_level_map(provider_id, &model.id, Some(level_map))?;
        let mut merged = model.thinking_level_map.take().unwrap_or_default();
        merged.extend(level_map.clone());
        model.thinking_level_map = Some(merged);
    }
    if let Some(input) = &override_config.input {
        validate_modalities(provider_id, &model.id, Some(input))?;
        model.capabilities.input_modalities = input.clone();
    }
    if let Some(input_limits) = &override_config.input_limits {
        model.input_limits = Some(merge_input_limits(
            model.input_limits.take(),
            input_limits.into(),
        ));
    }
    if let Some(cost) = &override_config.cost {
        let old = &model.cost;
        model.cost = ModelCost {
            input: cost.input.or(old.input),
            output: cost.output.or(old.output),
            cache_read: cost.cache_read.or(old.cache_read),
            cache_write: cost.cache_write.or(old.cache_write),
            tiers: cost
                .tiers
                .as_ref()
                .map(|tiers| tiers.iter().map(Into::into).collect())
                .unwrap_or_else(|| old.tiers.clone()),
        };
    }
    if let Some(prompt_cache) = &override_config.prompt_cache {
        let old = model.prompt_cache.as_ref();
        model.prompt_cache = Some(PromptCacheLifetimes {
            short_seconds: prompt_cache
                .short
                .or(old.and_then(|cache| cache.short_seconds)),
            long_seconds: prompt_cache
                .long
                .or(old.and_then(|cache| cache.long_seconds)),
        });
    }
    if let Some(context_window) = override_config.context_window {
        if context_window == 0 {
            bail!(
                "provider {provider_id:?}, model {:?}: contextWindow must be positive",
                model.id
            );
        }
        model.context_window = context_window;
    }
    if let Some(max_tokens) = override_config.max_tokens {
        if max_tokens == 0 {
            bail!(
                "provider {provider_id:?}, model {:?}: maxTokens must be positive",
                model.id
            );
        }
        model.max_output_tokens = max_tokens;
    }
    if let Some(params) = &override_config.sampling_params {
        merge_extra_object(&mut model.extra, "samplingParams", params)?;
    }
    if let Some(params) = &override_config.sampling_params_by_thinking_level {
        validate_thinking_level_params(provider_id, &model.id, Some(params))?;
        merge_extra_value(
            &mut model.extra,
            "samplingParamsByThinkingLevel",
            serde_json::to_value(params)?,
        )?;
    }
    if let Some(headers) = &override_config.headers {
        model.headers.extend(headers.clone());
    }
    if let Some(compat) = &override_config.compat {
        validate_compat(provider_id, Some(&model.id), Some(compat))?;
        model.compat = merge_compat(model.compat.take(), Some(compat.clone()));
    }
    Ok(())
}

fn merge_extra_object(
    extra: &mut BTreeMap<String, Value>,
    key: &str,
    override_value: &BTreeMap<String, Value>,
) -> Result<()> {
    let mut merged = extra
        .get(key)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    merged.extend(override_value.clone());
    extra.insert(key.to_owned(), Value::Object(merged));
    Ok(())
}

fn merge_input_limits(
    base: Option<ModelInputLimits>,
    override_limits: ModelInputLimits,
) -> ModelInputLimits {
    let base_images = base.as_ref().and_then(|limits| limits.images.as_ref());
    let override_images = override_limits.images.as_ref();
    let images = match (base_images, override_images) {
        (None, None) => None,
        (Some(base), None) => Some(base.clone()),
        (base, Some(override_images)) => Some(crate::ModelImageInputLimits {
            max_per_message: override_images
                .max_per_message
                .or_else(|| base.and_then(|base| base.max_per_message)),
            max_per_request: override_images
                .max_per_request
                .or_else(|| base.and_then(|base| base.max_per_request)),
            resize: match (
                base.and_then(|base| base.resize.as_ref()),
                override_images.resize.as_ref(),
            ) {
                (None, None) => None,
                (Some(base), None) => Some(base.clone()),
                (base, Some(override_resize)) => Some(crate::ModelImageResizeOptions {
                    max_width: override_resize
                        .max_width
                        .or_else(|| base.and_then(|base| base.max_width)),
                    max_height: override_resize
                        .max_height
                        .or_else(|| base.and_then(|base| base.max_height)),
                    max_bytes: override_resize
                        .max_bytes
                        .or_else(|| base.and_then(|base| base.max_bytes)),
                    jpeg_quality: override_resize
                        .jpeg_quality
                        .or_else(|| base.and_then(|base| base.jpeg_quality)),
                }),
            },
        }),
    };
    ModelInputLimits {
        max_request_bytes: override_limits
            .max_request_bytes
            .or_else(|| base.as_ref().and_then(|limits| limits.max_request_bytes)),
        images,
    }
}

fn validate_thinking_level_params(
    provider_id: &str,
    model_id: &str,
    levels: Option<&BTreeMap<String, BTreeMap<String, Value>>>,
) -> Result<()> {
    if let Some(levels) = levels {
        for level in levels.keys() {
            if !matches!(
                level.as_str(),
                "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
            ) {
                bail!(
                    "provider {provider_id:?}, model {model_id:?}: invalid samplingParamsByThinkingLevel key {level:?}"
                );
            }
        }
    }
    Ok(())
}

fn validate_thinking_level_map(
    provider_id: &str,
    model_id: &str,
    levels: Option<&BTreeMap<String, Option<String>>>,
) -> Result<()> {
    if let Some(levels) = levels {
        for level in levels.keys() {
            if !matches!(
                level.as_str(),
                "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
            ) {
                bail!(
                    "provider {provider_id:?}, model {model_id:?}: invalid thinkingLevelMap key {level:?}"
                );
            }
        }
    }
    Ok(())
}

fn validate_compat(
    provider_id: &str,
    model_id: Option<&str>,
    compat: Option<&Value>,
) -> Result<()> {
    if compat.is_some_and(|compat| !compat.is_object()) {
        if let Some(model_id) = model_id {
            bail!("provider {provider_id:?}, model {model_id:?}: compat must be an object");
        }
        bail!("provider {provider_id:?}: compat must be an object");
    }
    Ok(())
}

fn validate_model_metadata(
    provider_id: &str,
    model_id: &str,
    input_limits: Option<&ConfigInputLimits>,
    prompt_cache: Option<&ConfigPromptCache>,
) -> Result<()> {
    let positive = |value: Option<u64>| value.is_some_and(|value| value == 0);
    if prompt_cache.is_some_and(|cache| positive(cache.short) || positive(cache.long)) {
        bail!(
            "provider {provider_id:?}, model {model_id:?}: promptCache lifetimes must be positive"
        );
    }
    if let Some(limits) = input_limits {
        if positive(limits.max_request_bytes) {
            bail!(
                "provider {provider_id:?}, model {model_id:?}: inputLimits.maxRequestBytes must be positive"
            );
        }
        if let Some(images) = &limits.images {
            if positive(images.max_per_message) || positive(images.max_per_request) {
                bail!(
                    "provider {provider_id:?}, model {model_id:?}: image limits must be positive"
                );
            }
            if let Some(resize) = &images.resize
                && (positive(resize.max_width)
                    || positive(resize.max_height)
                    || positive(resize.max_bytes)
                    || resize
                        .jpeg_quality
                        .is_some_and(|quality| !(1..=100).contains(&quality)))
            {
                bail!(
                    "provider {provider_id:?}, model {model_id:?}: image resize values are outside the models.json schema"
                );
            }
        }
    }
    Ok(())
}

fn merge_extra_value(
    extra: &mut BTreeMap<String, Value>,
    key: &str,
    override_value: Value,
) -> Result<()> {
    let mut merged = extra
        .get(key)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(override_map) = override_value.as_object() {
        for (level, params) in override_map {
            let mut base = merged
                .get(level)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if let Some(params) = params.as_object() {
                base.extend(params.clone());
            }
            merged.insert(level.clone(), Value::Object(base));
        }
    }
    extra.insert(key.to_owned(), Value::Object(merged));
    Ok(())
}

fn merge_compat(base: Option<Value>, override_value: Option<Value>) -> Option<Value> {
    let Some(override_value) = override_value.and_then(|value| value.as_object().cloned()) else {
        return base;
    };
    let mut merged = base
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    for (key, value) in override_value {
        if matches!(
            key.as_str(),
            "openRouterRouting"
                | "vercelGatewayRouting"
                | "chatTemplateKwargs"
                | "chatTemplateArgs"
        ) && value.is_object()
        {
            let mut nested = merged
                .get(&key)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if let Some(value) = value.as_object() {
                nested.extend(value.clone());
            }
            merged.insert(key, Value::Object(nested));
        } else {
            merged.insert(key, value);
        }
    }
    Some(Value::Object(merged))
}

fn zero_cost() -> ModelCost {
    ModelCost {
        input: Some(0.0),
        output: Some(0.0),
        cache_read: Some(0.0),
        cache_write: Some(0.0),
        tiers: Vec::new(),
    }
}

impl From<&ConfigCost> for ModelCost {
    fn from(cost: &ConfigCost) -> Self {
        Self {
            input: Some(cost.input),
            output: Some(cost.output),
            cache_read: Some(cost.cache_read),
            cache_write: Some(cost.cache_write),
            tiers: cost.tiers.iter().map(Into::into).collect(),
        }
    }
}

impl From<&ConfigCostTier> for ModelCostTier {
    fn from(tier: &ConfigCostTier) -> Self {
        Self {
            input_tokens_above: tier.input_tokens_above,
            input: Some(tier.input),
            output: Some(tier.output),
            cache_read: Some(tier.cache_read),
            cache_write: Some(tier.cache_write),
        }
    }
}

impl From<&ConfigPromptCache> for PromptCacheLifetimes {
    fn from(cache: &ConfigPromptCache) -> Self {
        Self {
            short_seconds: cache.short,
            long_seconds: cache.long,
        }
    }
}

impl From<&ConfigInputLimits> for ModelInputLimits {
    fn from(limits: &ConfigInputLimits) -> Self {
        Self {
            max_request_bytes: limits.max_request_bytes,
            images: limits.images.as_ref().map(Into::into),
        }
    }
}

impl From<&ConfigImageLimits> for ModelImageInputLimits {
    fn from(limits: &ConfigImageLimits) -> Self {
        Self {
            max_per_message: limits.max_per_message,
            max_per_request: limits.max_per_request,
            resize: limits.resize.as_ref().map(Into::into),
        }
    }
}

impl From<&ConfigImageResize> for ModelImageResizeOptions {
    fn from(options: &ConfigImageResize) -> Self {
        Self {
            max_width: options.max_width,
            max_height: options.max_height,
            max_bytes: options.max_bytes,
            jpeg_quality: options.jpeg_quality,
        }
    }
}

fn validate_modalities(provider_id: &str, model_id: &str, input: Option<&[String]>) -> Result<()> {
    if let Some(input) = input {
        for modality in input {
            if !matches!(modality.as_str(), "text" | "image") {
                bail!(
                    "provider {provider_id:?}, model {model_id:?}: unsupported input modality {modality:?}"
                );
            }
        }
    }
    Ok(())
}

fn validate_base_url(provider_id: &str, base_url: &str) -> Result<()> {
    let parsed = reqwest::Url::parse(base_url)
        .with_context(|| format!("provider {provider_id:?}: invalid baseUrl {base_url:?}"))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        bail!("provider {provider_id:?}: baseUrl must be an absolute HTTP or HTTPS URL");
    }
    Ok(())
}

pub fn strip_json_comments(input: &str) -> String {
    let mut bytes = input.as_bytes().to_vec();
    let mut index = 0;
    let mut in_string = false;
    let mut escaped = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        if byte == b'"' {
            in_string = true;
            index += 1;
        } else if byte == b'/' && bytes.get(index + 1) == Some(&b'/') {
            bytes[index] = b' ';
            bytes[index + 1] = b' ';
            index += 2;
            while index < bytes.len() && bytes[index] != b'\n' {
                if bytes[index] != b'\r' {
                    bytes[index] = b' ';
                }
                index += 1;
            }
        } else if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
            bytes[index] = b' ';
            bytes[index + 1] = b' ';
            index += 2;
            while index < bytes.len() {
                if index + 1 < bytes.len() && bytes[index] == b'*' && bytes[index + 1] == b'/' {
                    bytes[index] = b' ';
                    bytes[index + 1] = b' ';
                    index += 2;
                    break;
                }
                if bytes[index] != b'\n' && bytes[index] != b'\r' {
                    bytes[index] = b' ';
                }
                index += 1;
            }
        } else {
            index += 1;
        }
    }
    String::from_utf8(bytes).expect("replacing comments preserves UTF-8")
}

#[cfg(test)]
mod json_comment_tests {
    #[test]
    fn strips_line_and_block_comments_without_touching_strings() {
        let input = r#"{
            // line comment
            "url": "https://example.com/a//b",
            /* block comment */
            "value": 1
        }"#;
        let stripped = super::strip_json_comments(input);
        assert!(!stripped.contains("// line comment"));
        assert!(!stripped.contains("/* block comment */"));
        let parsed: serde_json::Value =
            serde_json::from_str(&stripped).expect("stripped settings are valid JSON");
        assert_eq!(parsed["url"], "https://example.com/a//b");
        assert_eq!(parsed["value"], 1);
    }
}
