//! Pi-compatible chat provider configuration from `~/.vanora/models.json`.
//!
//! This is the Rust runtime's local provider catalog. Pi owns login; literal,
//! environment-template, and command API keys use the same value syntax as Pi.

use std::{
    collections::{BTreeMap, HashMap},
    env, fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::SystemTime,
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::runtime::{
    ModelCapabilities, ModelCost, ModelCostTier, ModelImageInputLimits, ModelImageResizeOptions,
    ModelInputLimits, ModelRecord, PromptCacheLifetimes, ProviderKind, fetch_radius_gateway_config,
    load_legacy_radius_gateway_config,
    model_catalog::{
        RemoteCatalogRefreshOptions, RemoteModelCatalogClient, TypedProviderCatalog, chat_models,
        merge_provider_models, parse_remote_model_catalog_cache, personalize_openrouter_catalog,
        replace_authoritative_dynamic_provider_models, replace_dynamic_provider_classifier_models,
        replace_dynamic_provider_image_models, replace_dynamic_provider_models,
    },
    provider::{ProviderApi, provider_spec},
    radius_gateway_classifier_models, radius_gateway_image_models, radius_gateway_models,
    radius_typed_models_store_entry,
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
    providers: BTreeMap<String, Value>,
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

/// One parsed model file, valid while its size and modification time match.
struct CachedFileValue<T> {
    len: u64,
    modified: Option<SystemTime>,
    value: Arc<T>,
}

/// Process-wide cache of parsed model files.
///
/// Startup and the model picker load `~/.vanora/models.json` and
/// `~/.vanora/models-store.json` repeatedly. Reusing the parsed value when a
/// file's size and mtime are unchanged avoids re-reading and re-parsing it.
struct ParsedFileCache<T> {
    entries: OnceLock<Mutex<HashMap<PathBuf, CachedFileValue<T>>>>,
}

impl<T> ParsedFileCache<T> {
    const fn new() -> Self {
        Self {
            entries: OnceLock::new(),
        }
    }

    fn entries(&self) -> &Mutex<HashMap<PathBuf, CachedFileValue<T>>> {
        self.entries.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn cached(&self, path: &Path, metadata: &fs::Metadata) -> Option<Arc<T>> {
        let modified = metadata.modified().ok()?;
        let entries = self
            .entries()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = entries.get(path)?;
        (entry.len == metadata.len() && entry.modified == Some(modified))
            .then(|| Arc::clone(&entry.value))
    }

    fn store(&self, path: &Path, metadata: &fs::Metadata, value: T) -> Arc<T> {
        let value = Arc::new(value);
        let Ok(modified) = metadata.modified() else {
            return value;
        };
        let entry = CachedFileValue {
            len: metadata.len(),
            modified: Some(modified),
            value: Arc::clone(&value),
        };
        self.entries()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(path.to_path_buf(), entry);
        value
    }
}

fn same_file_stamp(current: &fs::Metadata, expected: &fs::Metadata) -> bool {
    current.len() == expected.len() && current.modified().ok() == expected.modified().ok()
}

static MODELS_JSON_CACHE: ParsedFileCache<ModelConfig> = ParsedFileCache::new();
static MODEL_STORE_CACHE: ParsedFileCache<BTreeMap<String, Value>> = ParsedFileCache::new();

/// Parsed provider configuration. It follows Pi's provider and chat-model
/// fields; OAuth login and extension callbacks are not configured here.
#[derive(Clone, Debug, Default)]
pub struct ModelConfig {
    providers: BTreeMap<String, ModelProviderConfig>,
    warnings: Vec<String>,
}

impl ModelConfig {
    fn default_path() -> Option<PathBuf> {
        env::var_os("VANORA_MODELS_PATH")
            .map(PathBuf::from)
            .or_else(|| {
                crate::runtime::resolve_agent_dir()
                    .ok()
                    .map(|dir| dir.join("models.json"))
            })
    }

    /// Load Vanora's user provider file (`~/.vanora/models.json`).
    ///
    /// `VANORA_MODELS_PATH` may point to another file. Missing files mean an
    /// empty configuration; malformed files and unsupported fields are errors.
    pub fn load_default() -> Result<Self> {
        Self::load_default_shared().map(Arc::unwrap_or_clone)
    }

    /// Share the parsed user provider file with a caller that only reads it.
    ///
    /// File resolution and errors match [`Self::load_default`], but the cached
    /// parse comes back as an `Arc` instead of the deep clone `load` hands to
    /// owners.
    pub fn load_default_shared() -> Result<Arc<Self>> {
        Self::load_shared(Self::default_path())
    }

    /// Load Vanora's user provider file without failing startup on malformed
    /// JSON, returning any per-provider or whole-file diagnostics as warnings.
    pub fn load_default_lenient() -> (Arc<Self>, Vec<String>) {
        Self::load_lenient(Self::default_path())
    }

    /// Load one `models.json` file leniently, falling back to an empty config
    /// with a diagnostic warning if the file cannot be read or parsed.
    pub fn load_lenient(path: Option<PathBuf>) -> (Arc<Self>, Vec<String>) {
        match Self::load_shared(path) {
            Ok(config) => {
                let warnings = config.warnings().to_vec();
                (config, warnings)
            }
            Err(error) => (Arc::new(Self::default()), vec![format!("{error:#}")]),
        }
    }

    /// Non-fatal diagnostics recorded while loading providers from `models.json`.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Load one models.json file. A missing path or file yields an empty config.
    ///
    /// The parsed configuration is cached until the file's size or mtime
    /// changes, so repeated loads skip reading and parsing it.
    pub fn load(path: Option<PathBuf>) -> Result<Self> {
        Self::load_shared(path).map(Arc::unwrap_or_clone)
    }

    /// Load one models.json file and share the cached parse with the caller.
    ///
    /// Read-only call sites use this to skip the deep clone [`Self::load`]
    /// performs for its owned return value. The result is a snapshot: a later
    /// write to the file is only observed by loading it again.
    pub fn load_shared(path: Option<PathBuf>) -> Result<Arc<Self>> {
        let Some(path) = path else {
            return Ok(Arc::new(Self::default()));
        };
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Arc::new(Self::default()));
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("read model configuration {}", path.display()));
            }
        };
        if let Some(config) = MODELS_JSON_CACHE.cached(&path, &metadata) {
            return Ok(config);
        }
        let config = Self::parse(&path)?;
        if fs::metadata(&path).is_ok_and(|current| same_file_stamp(&current, &metadata)) {
            return Ok(MODELS_JSON_CACHE.store(&path, &metadata, config));
        }
        Ok(Arc::new(config))
    }

    fn parse(path: &Path) -> Result<Self> {
        let contents = fs::read_to_string(path)
            .with_context(|| format!("read model configuration {}", path.display()))?;
        let contents = contents.strip_prefix('\u{feff}').unwrap_or(&contents);
        let contents = strip_json_comments(contents);
        let file: ModelsFile = serde_json::from_str(&contents)
            .with_context(|| format!("parse model configuration {}", path.display()))?;
        let _ = file.schema;
        let mut providers = BTreeMap::new();
        let mut warnings = Vec::new();
        for (provider_id, value) in file.providers {
            let config = match serde_json::from_value::<ModelProviderConfig>(value) {
                Ok(config) => config,
                Err(error) => {
                    warnings.push(format!(
                        "ignoring invalid model provider {provider_id:?} in {}: {error}",
                        path.display()
                    ));
                    continue;
                }
            };
            if let Err(error) = Self::validate_provider(&provider_id, &config) {
                warnings.push(format!(
                    "ignoring invalid model provider {provider_id:?} in {}: {error:#}",
                    path.display()
                ));
                continue;
            }
            providers.insert(provider_id, config);
        }
        let mut config = Self {
            providers,
            warnings,
        };
        let provider_ids = config.provider_ids().map(str::to_owned).collect::<Vec<_>>();
        for provider_id in provider_ids {
            if let Err(error) = config.provider_kind(&provider_id) {
                config.warnings.push(format!(
                    "ignoring invalid model provider {provider_id:?} in {}: {error:#}",
                    path.display()
                ));
                config.providers.remove(&provider_id);
            }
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
            crate::runtime::provider::ConfiguredProviderRuntime {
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

    fn validate_provider(provider_id: &str, config: &ModelProviderConfig) -> Result<()> {
        if config.oauth.is_some() {
            bail!(
                "provider {provider_id:?}: models.json oauth is unsupported; configure API-key auth"
            );
        }
        if let Some(api) = &config.api {
            if api.is_empty() {
                bail!("provider {provider_id:?}: api cannot be empty");
            }
            api.parse::<ProviderApi>()
                .with_context(|| format!("provider {provider_id:?} has unsupported api {api:?}"))?;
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
                bail!("provider {provider_id:?}, modelOverride {model_id:?}: name cannot be empty");
            }
            if override_config.context_window == Some(0) || override_config.max_tokens == Some(0) {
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
        (base, Some(override_images)) => Some(crate::runtime::ModelImageInputLimits {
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
                (base, Some(override_resize)) => Some(crate::runtime::ModelImageResizeOptions {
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

/// Timeout for the best-effort startup model catalog refresh.
pub const MODEL_CATALOG_REFRESH_TIMEOUT_MS: u64 = 5_000;

/// Failure of a bounded provider model catalog refresh.
#[derive(Debug)]
pub enum ModelCatalogRefreshError {
    TimedOut(u128),
    Failed(anyhow::Error),
}

impl std::fmt::Display for ModelCatalogRefreshError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TimedOut(ms) => write!(
                formatter,
                "timed out after {ms} ms; using the cached catalog"
            ),
            Self::Failed(error) => std::fmt::Display::fmt(error, formatter),
        }
    }
}

impl std::error::Error for ModelCatalogRefreshError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::TimedOut(_) => None,
            Self::Failed(error) => Some(error.as_ref()),
        }
    }
}

/// Refresh one provider's remote catalog metadata with the default bounded
/// startup timeout. Failures are reported but never abort the caller.
pub async fn refresh_provider_model_catalog(
    provider_id: &str,
    credential: Option<&str>,
    base_url: Option<&str>,
) {
    refresh_provider_model_catalog_with_timeout(
        provider_id,
        credential,
        base_url,
        std::time::Duration::from_millis(MODEL_CATALOG_REFRESH_TIMEOUT_MS),
    )
    .await;
}

/// Report refresh diagnostics on stderr and indicate whether the attempt finished before the timeout.
pub async fn refresh_provider_model_catalog_with_timeout(
    provider_id: &str,
    credential: Option<&str>,
    base_url: Option<&str>,
    timeout: std::time::Duration,
) -> bool {
    match refresh_provider_model_catalog_with_diagnostics(
        provider_id,
        credential,
        base_url,
        timeout,
        |warning| log::warn!("vanora: {warning}"),
    )
    .await
    {
        Ok(()) => true,
        Err(error @ ModelCatalogRefreshError::TimedOut(_)) => {
            log::warn!("vanora: model catalog refresh for {provider_id} {error}");
            false
        }
        Err(error) => {
            log::warn!("vanora: model catalog refresh for {provider_id} failed: {error:#}");
            true
        }
    }
}

/// Refresh with a timeout, returning failures and routing recoverable warnings through the caller.
pub async fn refresh_provider_model_catalog_with_diagnostics(
    provider_id: &str,
    credential: Option<&str>,
    base_url: Option<&str>,
    timeout: std::time::Duration,
    mut report_warning: impl FnMut(String),
) -> Result<(), ModelCatalogRefreshError> {
    await_bounded(
        refresh_provider_model_catalog_inner(
            provider_id,
            credential,
            base_url,
            &mut report_warning,
        ),
        timeout,
    )
    .await
}

async fn await_bounded<F>(
    future: F,
    timeout: std::time::Duration,
) -> Result<(), ModelCatalogRefreshError>
where
    F: std::future::Future<Output = Result<()>>,
{
    tokio::time::timeout(timeout, future)
        .await
        .map_err(|_| ModelCatalogRefreshError::TimedOut(timeout.as_millis()))?
        .map_err(ModelCatalogRefreshError::Failed)
}

/// Read the cached model catalog store, reusing a parsed copy while the file's
/// size and modification time are unchanged.
///
/// A missing file is an empty store that may be persisted. An unreadable or malformed file
/// produces a warning and an empty store that cannot be persisted. Callers share the parse and
/// clone it with [`Arc::make_mut`] only when they write an entry.
fn load_model_catalog_store_shared(
    store_path: &Path,
    report_warning: &mut impl FnMut(String),
) -> (Arc<BTreeMap<String, Value>>, bool) {
    let metadata = match fs::metadata(store_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (Arc::new(BTreeMap::new()), true);
        }
        Err(error) => {
            report_warning(format!(
                "cannot read model catalog cache {}: {error}",
                store_path.display()
            ));
            return (Arc::new(BTreeMap::new()), false);
        }
    };
    if let Some(store) = MODEL_STORE_CACHE.cached(store_path, &metadata) {
        return (store, true);
    }
    match fs::read(store_path) {
        Ok(bytes) => match serde_json::from_slice::<BTreeMap<String, Value>>(&bytes) {
            Ok(store) => {
                if fs::metadata(store_path)
                    .is_ok_and(|current| same_file_stamp(&current, &metadata))
                {
                    return (MODEL_STORE_CACHE.store(store_path, &metadata, store), true);
                }
                (Arc::new(store), true)
            }
            Err(error) => {
                report_warning(format!(
                    "cannot parse model catalog cache {}: {error}",
                    store_path.display()
                ));
                (Arc::new(BTreeMap::new()), false)
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            (Arc::new(BTreeMap::new()), true)
        }
        Err(error) => {
            report_warning(format!(
                "cannot read model catalog cache {}: {error}",
                store_path.display()
            ));
            (Arc::new(BTreeMap::new()), false)
        }
    }
}

/// Owned wrapper over [`load_model_catalog_store_shared`] for the store tests.
#[cfg(test)]
fn load_model_catalog_store(store_path: &Path) -> (BTreeMap<String, Value>, bool) {
    let (store, can_persist) = load_model_catalog_store_shared(store_path, &mut |_| {});
    (Arc::unwrap_or_clone(store), can_persist)
}

/// Restore cached remote provider model overlays from `<agent_dir>/models-store.json`
/// without performing any network requests.
///
/// Called during startup before model selection so cached dynamic catalogs (including
/// Radius gateway models and newer pi.dev metadata overlays) are available immediately.
pub fn restore_cached_model_catalogs() {
    let Ok(data_dir) = crate::runtime::resolve_agent_dir() else {
        return;
    };
    let store_path = data_dir.join("models-store.json");
    let (store, _) = load_model_catalog_store_shared(&store_path, &mut |warning| {
        log::warn!("vanora: {warning}");
    });
    let local_generated_at_ms = RemoteCatalogRefreshOptions::default().local_generated_at_ms;

    // Restore Radius from its authoritative models-store entry (or legacy auth.json fallback).
    let radius_stored = store.get("radius").cloned().and_then(|value| {
        match parse_remote_model_catalog_cache("radius", value) {
            Ok(cache) if cache.last_modified.is_none() && cache.etag.is_none() => Some(cache),
            Ok(_) | Err(_) => None,
        }
    });
    if let Some(stored) = radius_stored {
        replace_authoritative_dynamic_provider_models("radius", stored.models);
        replace_dynamic_provider_image_models("radius", stored.images);
        replace_dynamic_provider_classifier_models("radius", stored.classifiers);
    } else if let Ok(Some(config)) = load_legacy_radius_gateway_config() {
        let models = radius_gateway_models("radius", &config);
        let images = radius_gateway_image_models("radius", &config);
        let classifiers = radius_gateway_classifier_models("radius", &config);
        if !models.is_empty() || !images.is_empty() || !classifiers.is_empty() {
            replace_authoritative_dynamic_provider_models("radius", models);
            replace_dynamic_provider_image_models("radius", images);
            replace_dynamic_provider_classifier_models("radius", classifiers);
        }
    }

    for (provider_id, value) in store.iter() {
        if provider_id == "radius"
            || provider_id == crate::runtime::provider::VANORA_PROVIDER_ID
            || provider_spec(provider_id).is_none()
        {
            continue;
        }
        let Ok(cache) = parse_remote_model_catalog_cache(provider_id, value.clone()) else {
            continue;
        };
        let catalog = cache.catalog_newer_than(local_generated_at_ms);
        let models = if provider_id == "openrouter" {
            merge_provider_models("openrouter", &catalog.models)
        } else {
            catalog.models
        };
        replace_dynamic_provider_models(provider_id, models);
        replace_dynamic_provider_image_models(provider_id, catalog.images);
        replace_dynamic_provider_classifier_models(provider_id, catalog.classifiers);
    }
}

async fn refresh_provider_model_catalog_inner(
    provider_id: &str,
    credential: Option<&str>,
    base_url: Option<&str>,
    report_warning: &mut impl FnMut(String),
) -> Result<()> {
    if provider_id == "radius" {
        return refresh_radius_model_catalog_inner(credential, base_url, report_warning).await;
    }
    if provider_id == crate::runtime::provider::VANORA_PROVIDER_ID {
        return match credential.filter(|key| !key.is_empty()) {
            Some(key) if crate::runtime::provider::vanora_oauth_session_id(key).is_none() => {
                crate::runtime::provider::refresh_vanora_catalog(key).await
            }
            _ => match crate::runtime::resolve_pi_credential_token(provider_id).await {
                Ok(Some(token)) if !token.is_empty() => {
                    crate::runtime::provider::refresh_vanora_catalog(&token).await
                }
                Ok(_) => crate::runtime::login_provider_models(provider_id)
                    .await
                    .map(|_| ()),
                Err(error) => Err(error),
            },
        };
    }

    let Ok(data_dir) = crate::runtime::resolve_agent_dir() else {
        replace_dynamic_provider_models(provider_id, Vec::new());
        replace_dynamic_provider_image_models(provider_id, Vec::new());
        replace_dynamic_provider_classifier_models(provider_id, Vec::new());
        bail!("cannot locate the home directory; using bundled model catalog");
    };
    let store_path = data_dir.join("models-store.json");
    let (mut store, can_persist) = load_model_catalog_store_shared(&store_path, report_warning);
    let stored = store.get(provider_id).cloned().and_then(|value| {
        match parse_remote_model_catalog_cache(provider_id, value) {
            Ok(cache) => Some(cache),
            Err(error) => {
                report_warning(format!(
                    "ignoring invalid model catalog entry for {provider_id}: {error}"
                ));
                None
            }
        }
    });

    let result = RemoteModelCatalogClient::default()
        .refresh_provider(
            provider_id,
            stored.as_ref(),
            RemoteCatalogRefreshOptions::default(),
        )
        .await;
    let (catalog, result) = match result {
        Ok(refresh) => {
            if let Some(cache) = refresh.cache {
                match serde_json::to_value(cache) {
                    Ok(cache) => {
                        Arc::make_mut(&mut store).insert(provider_id.to_owned(), cache);
                        if can_persist
                            && let Err(error) =
                                persist_model_catalog_store(&data_dir, &store_path, &store)
                        {
                            report_warning(format!("cannot save model catalog cache: {error}"));
                        }
                    }
                    Err(error) => {
                        report_warning(format!("cannot serialize model catalog cache: {error}"));
                    }
                }
            }
            let catalog = TypedProviderCatalog {
                models: refresh.models,
                images: refresh.images,
                classifiers: refresh.classifiers,
                raw_typed_models: refresh.raw_typed_models,
            };
            let result = match refresh.error {
                Some(error) => Err(anyhow::Error::msg(error)),
                None => Ok(()),
            };
            (catalog, result)
        }
        Err(error) => (
            stored
                .as_ref()
                .map(|cache| cache.catalog_newer_than(0))
                .unwrap_or_default(),
            Err(error),
        ),
    };
    let TypedProviderCatalog {
        models: remote_models,
        images,
        classifiers,
        raw_typed_models,
    } = catalog;
    let (models, image_models, classifier_models) = if provider_id == "openrouter" {
        let unpersonalized_models = merge_provider_models(provider_id, &remote_models);
        let personalization_catalog = TypedProviderCatalog {
            models: unpersonalized_models.clone(),
            images: images.clone(),
            classifiers: classifiers.clone(),
            raw_typed_models,
        };
        match personalize_openrouter_catalog(personalization_catalog, credential, base_url, None)
            .await
        {
            Ok(personalized) => (
                personalized.models,
                personalized.images,
                personalized.classifiers,
            ),
            Err(error) => {
                report_warning(format!(
                    "OpenRouter model catalog personalization failed; using the unpersonalized catalog: {error:#}"
                ));
                (unpersonalized_models, images, classifiers)
            }
        }
    } else {
        (remote_models, images, classifiers)
    };
    // This is a metadata overlay only. `find_model` can still fall back to bundled static
    // records, so OpenRouter personalization does not reject an explicitly supplied model ID.
    replace_dynamic_provider_models(provider_id, models);
    replace_dynamic_provider_image_models(provider_id, image_models);
    replace_dynamic_provider_classifier_models(provider_id, classifier_models);
    result
}

async fn refresh_radius_model_catalog_inner(
    credential: Option<&str>,
    gateway: Option<&str>,
    report_warning: &mut impl FnMut(String),
) -> Result<()> {
    let use_bundled_catalog = radius_gateway_uses_default_catalog(gateway);
    let store_paths = crate::runtime::resolve_agent_dir().ok().map(|data_dir| {
        let store_path = data_dir.join("models-store.json");
        (data_dir, store_path)
    });
    let (mut store, can_persist) = match &store_paths {
        Some((_, store_path)) => load_model_catalog_store_shared(store_path, report_warning),
        None => {
            report_warning(
                "cannot locate the home directory; Radius models will not be persisted".to_owned(),
            );
            (Arc::new(BTreeMap::new()), false)
        }
    };

    let stored = store.get("radius").cloned().and_then(|value| {
        match parse_remote_model_catalog_cache("radius", value) {
            // Vanora previously used the generic pi.dev cache for Radius.
            // That feed is not account-specific and cannot stand in for the
            // gateway's authoritative `/v1/config` model list.
            Ok(cache) if cache.last_modified.is_none() && cache.etag.is_none() => Some(cache),
            Ok(_) => None,
            Err(error) => {
                report_warning(format!(
                    "ignoring invalid Radius model catalog cache: {error}"
                ));
                None
            }
        }
    });

    // A stored entry, including an empty one, is authoritative. Only import
    // gatewayConfig from auth.json when no ModelsStore entry exists.
    let (models, images, classifiers, authoritative) = if let Some(stored) = &stored {
        (
            stored.models.clone(),
            stored.images.clone(),
            stored.classifiers.clone(),
            true,
        )
    } else {
        match load_legacy_radius_gateway_config() {
            Ok(Some(config)) => {
                let models = radius_gateway_models("radius", &config);
                let images = radius_gateway_image_models("radius", &config);
                let classifiers = radius_gateway_classifier_models("radius", &config);
                let authoritative = !models.is_empty()
                    || !images.is_empty()
                    || !classifiers.is_empty()
                    || !use_bundled_catalog;
                (models, images, classifiers, authoritative)
            }
            Ok(None) => (Vec::new(), Vec::new(), Vec::new(), !use_bundled_catalog),
            Err(error) => {
                report_warning(format!(
                    "cannot read legacy Radius model catalog: {error:#}"
                ));
                (Vec::new(), Vec::new(), Vec::new(), !use_bundled_catalog)
            }
        }
    };
    if authoritative {
        replace_authoritative_dynamic_provider_models("radius", models.clone());
    } else {
        replace_dynamic_provider_models("radius", models.clone());
    }
    replace_dynamic_provider_image_models("radius", images.clone());
    replace_dynamic_provider_classifier_models("radius", classifiers.clone());

    let imported_legacy = stored.is_none() && authoritative;
    if imported_legacy {
        let checked_at = radius_catalog_checked_at();
        Arc::make_mut(&mut store).insert(
            "radius".to_owned(),
            radius_typed_models_store_entry(&models, &images, &classifiers, checked_at),
        );
        persist_radius_model_catalog_store(
            store_paths.as_ref(),
            can_persist,
            &store,
            report_warning,
        );
    }

    if credential.is_none_or(str::is_empty) {
        return Ok(());
    }

    let config = fetch_radius_gateway_config(gateway, credential).await?;
    let models = radius_gateway_models("radius", &config);
    let images = radius_gateway_image_models("radius", &config);
    let classifiers = radius_gateway_classifier_models("radius", &config);
    replace_authoritative_dynamic_provider_models("radius", models.clone());
    replace_dynamic_provider_image_models("radius", images.clone());
    replace_dynamic_provider_classifier_models("radius", classifiers.clone());
    Arc::make_mut(&mut store).insert(
        "radius".to_owned(),
        radius_typed_models_store_entry(
            &models,
            &images,
            &classifiers,
            radius_catalog_checked_at(),
        ),
    );
    persist_radius_model_catalog_store(store_paths.as_ref(), can_persist, &store, report_warning);
    Ok(())
}

fn radius_gateway_uses_default_catalog(gateway: Option<&str>) -> bool {
    const DEFAULT_GATEWAY: &str = "https://radius.pi.dev";
    const GATEWAY_ENV: &str = "PI_RADIUS_GATEWAY";

    let gateway = gateway
        .filter(|gateway| !gateway.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| env::var(GATEWAY_ENV).ok())
        .unwrap_or_else(|| DEFAULT_GATEWAY.to_owned());
    let with_scheme = if gateway
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("http://"))
        || gateway
            .get(..8)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
    {
        gateway
    } else {
        format!("https://{gateway}")
    };
    with_scheme.trim_end_matches('/') == DEFAULT_GATEWAY
}

fn radius_catalog_checked_at() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

fn persist_radius_model_catalog_store(
    paths: Option<&(PathBuf, PathBuf)>,
    can_persist: bool,
    store: &BTreeMap<String, serde_json::Value>,
    report_warning: &mut impl FnMut(String),
) {
    let Some((data_dir, store_path)) = paths else {
        return;
    };
    if can_persist && let Err(error) = persist_model_catalog_store(data_dir, store_path, store) {
        report_warning(format!("cannot save Radius model catalog cache: {error}"));
    }
}

fn persist_model_catalog_store(
    data_dir: &std::path::Path,
    store_path: &std::path::Path,
    store: &BTreeMap<String, serde_json::Value>,
) -> Result<()> {
    std::fs::create_dir_all(data_dir)
        .with_context(|| format!("create model catalog directory {}", data_dir.display()))?;
    let contents = serde_json::to_vec_pretty(store).context("serialize model catalog cache")?;
    std::fs::write(store_path, contents)
        .with_context(|| format!("write model catalog cache {}", store_path.display()))?;
    if let Ok(metadata) = fs::metadata(store_path) {
        MODEL_STORE_CACHE.store(store_path, &metadata, store.clone());
    }
    Ok(())
}

#[cfg(test)]
mod model_config_tests {
    use super::*;

    fn write_models(contents: &str) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut file, contents.as_bytes()).unwrap();
        file
    }

    #[test]
    fn invalid_providers_are_skipped_without_dropping_valid_or_builtin_providers() {
        let file = write_models(
            r#"{
                "providers": {
                    "valid-fixture": {
                        "api": "openai-completions",
                        "apiKey": "fixture-key",
                        "baseUrl": "http://127.0.0.1:9/v1",
                        "models": [{"id": "fixture-model"}]
                    },
                    "invalid-fixture": {
                        "api": "not-a-real-api",
                        "baseUrl": "http://127.0.0.1:9/v1",
                        "models": [{"id": "bad-model"}]
                    },
                    "openai": {
                        "baseUrl": "not a URL",
                        "models": [{"id": "broken-override"}]
                    }
                }
            }"#,
        );

        let config = ModelConfig::load(Some(file.path().to_path_buf())).unwrap();
        assert_eq!(config.provider_ids().collect::<Vec<_>>(), ["valid-fixture"]);
        assert_eq!(config.chat_models("valid-fixture").unwrap().len(), 1);
        assert!(config.provider_kind("invalid-fixture").unwrap().is_none());
        // The invalid override is removed, so the bundled OpenAI catalog remains.
        assert!(config.provider_kind("openai").unwrap().is_some());
        assert!(!config.chat_models("openai").unwrap().is_empty());
        assert_eq!(config.warnings().len(), 2, "{:?}", config.warnings());
    }

    #[test]
    fn cached_loads_retain_provider_field_type_warnings_and_lenient_load_recovers_from_syntax_errors()
     {
        let typo_file = write_models(
            r#"{
                "providers": {
                    "typo-provider": {
                        "api": "openai-completions",
                        "baseUrl": "http://127.0.0.1:9/v1",
                        "models": [{"id": "m", "contextWindow": "32000"}]
                    }
                }
            }"#,
        );
        let path = typo_file.path().to_path_buf();
        let first = ModelConfig::load_shared(Some(path.clone())).unwrap();
        let second = ModelConfig::load_shared(Some(path.clone())).unwrap();
        assert_eq!(first.warnings().len(), 1, "{:?}", first.warnings());
        assert!(
            first.warnings()[0].contains("typo-provider"),
            "{:?}",
            first.warnings()
        );
        assert_eq!(second.warnings(), first.warnings());

        let broken_file = write_models("{\"providers\": {");
        let (fallback, warnings) =
            ModelConfig::load_lenient(Some(broken_file.path().to_path_buf()));
        assert!(fallback.provider_ids().next().is_none());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("parse model configuration"),
            "{warnings:?}"
        );
    }

    #[test]
    fn malformed_whole_file_still_returns_an_error_and_no_providers() {
        let file = write_models("{\"providers\": {");
        let error = ModelConfig::load(Some(file.path().to_path_buf())).unwrap_err();
        assert!(error.to_string().contains("parse model configuration"));
    }

    #[test]
    fn failed_parse_reports_the_same_error_on_every_load() {
        let file = write_models("{\"providers\": {");
        let first = ModelConfig::load(Some(file.path().to_path_buf())).unwrap_err();
        let second = ModelConfig::load(Some(file.path().to_path_buf())).unwrap_err();
        assert_eq!(first.to_string(), second.to_string());
        assert!(second.to_string().contains("parse model configuration"));
    }

    #[cfg(unix)]
    #[test]
    fn load_shared_reuses_the_cached_parse_while_load_returns_an_owned_copy() {
        const PROVIDERS: &str = r#"{"providers":{"aa":{"api":"openai-completions","baseUrl":"http://127.0.0.1:9/v1","models":[{"id":"m"}]}}}"#;

        let file = write_models(PROVIDERS);
        let path = file.path().to_path_buf();
        let first = ModelConfig::load_shared(Some(path.clone())).unwrap();
        let second = ModelConfig::load_shared(Some(path.clone())).unwrap();
        assert!(
            Arc::ptr_eq(&first, &second),
            "read-only loads share one cached parse"
        );

        let owned = ModelConfig::load(Some(path)).unwrap();
        assert_eq!(owned.provider_ids().collect::<Vec<_>>(), ["aa"]);
    }

    #[cfg(unix)]
    #[test]
    fn model_config_cache_reuses_the_parsed_file_until_size_or_mtime_changes() {
        use std::time::Duration;

        const FIRST: &str = r#"{"providers":{"aa":{"api":"openai-completions","baseUrl":"http://127.0.0.1:9/v1","models":[{"id":"m"}]}}}"#;
        const SECOND: &str = r#"{"providers":{"bb":{"api":"openai-completions","baseUrl":"http://127.0.0.1:9/v1","models":[{"id":"m"}]}}}"#;

        let file = write_models(FIRST);
        let path = file.path().to_path_buf();
        let first = ModelConfig::load(Some(path.clone())).unwrap();
        assert_eq!(first.provider_ids().collect::<Vec<_>>(), ["aa"]);
        let original = std::fs::metadata(&path).unwrap().modified().unwrap();

        // Same length and the same mtime: the cached parse is reused.
        std::fs::write(&path, SECOND).unwrap();
        let handle = std::fs::File::options().write(true).open(&path).unwrap();
        handle.set_modified(original).unwrap();
        let reused = ModelConfig::load(Some(path.clone())).unwrap();
        assert_eq!(reused.provider_ids().collect::<Vec<_>>(), ["aa"]);

        // A changed mtime invalidates the cache.
        handle
            .set_modified(original + Duration::from_secs(1))
            .unwrap();
        let changed = ModelConfig::load(Some(path)).unwrap();
        assert_eq!(changed.provider_ids().collect::<Vec<_>>(), ["bb"]);
    }

    #[test]
    fn malformed_model_store_keeps_the_existing_error_behavior() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("models-store.json");
        std::fs::write(&path, "{ not json").unwrap();
        let (store, can_persist) = load_model_catalog_store(&path);
        assert!(store.is_empty());
        assert!(!can_persist);
    }

    #[test]
    fn malformed_model_store_is_not_cached() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("models-store.json");
        std::fs::write(&path, "{ not json").unwrap();
        for _ in 0..2 {
            let (store, can_persist) = load_model_catalog_store(&path);
            assert!(store.is_empty());
            assert!(!can_persist);
        }

        // The failed parse must not be cached: fixing the file is observed.
        std::fs::write(&path, r#"{"fixed":{"models":[]}}"#).unwrap();
        let (store, can_persist) = load_model_catalog_store(&path);
        assert!(can_persist);
        assert!(store.contains_key("fixed"));
    }

    #[cfg(unix)]
    #[test]
    fn persist_model_catalog_store_updates_the_cached_entry() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("models-store.json");
        std::fs::write(&path, r#"{"first":{"models":[]}}"#).unwrap();
        let (mut store, can_persist) = load_model_catalog_store(&path);
        assert!(can_persist);
        assert!(store.contains_key("first"));

        store.insert("second".to_owned(), serde_json::json!({"models": []}));
        persist_model_catalog_store(directory.path(), &path, &store).unwrap();
        let persisted = std::fs::metadata(&path).unwrap();

        // Replace the file with an unparsable decoy of the same length and
        // restore the persisted mtime: only the write-through cache can return
        // the two-entry store after this.
        let decoy = vec![b' '; std::fs::read(&path).unwrap().len()];
        std::fs::write(&path, decoy).unwrap();
        let handle = std::fs::File::options().write(true).open(&path).unwrap();
        handle.set_modified(persisted.modified().unwrap()).unwrap();

        let (cached, can_persist) = load_model_catalog_store(&path);
        assert!(can_persist);
        assert_eq!(cached.len(), 2);
        assert!(cached.contains_key("second"));
    }

    #[cfg(unix)]
    #[test]
    fn model_store_cache_reuses_the_parsed_file_until_size_or_mtime_changes() {
        use std::time::Duration;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("models-store.json");
        std::fs::write(&path, r#"{"first":{"models":[]}}"#).unwrap();
        let (first, can_persist) = load_model_catalog_store(&path);
        assert!(can_persist);
        assert!(first.contains_key("first"));
        let original = std::fs::metadata(&path).unwrap().modified().unwrap();

        // Same length and the same mtime: the cached parse is reused.
        std::fs::write(&path, r#"{"other":{"models":[]}}"#).unwrap();
        let handle = std::fs::File::options().write(true).open(&path).unwrap();
        handle.set_modified(original).unwrap();
        let (reused, can_persist) = load_model_catalog_store(&path);
        assert!(can_persist);
        assert!(reused.contains_key("first"));
        assert!(!reused.contains_key("other"));

        // A changed mtime invalidates the cache.
        handle
            .set_modified(original + Duration::from_secs(1))
            .unwrap();
        let (changed, can_persist) = load_model_catalog_store(&path);
        assert!(can_persist);
        assert!(changed.contains_key("other"));
    }

    #[test]
    fn bounded_catalog_refresh_distinguishes_completion_failure_and_timeout() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let timeout = std::time::Duration::from_millis(1);
            assert!(matches!(
                await_bounded(std::future::pending(), timeout).await,
                Err(ModelCatalogRefreshError::TimedOut(1))
            ));
            assert!(
                await_bounded(std::future::ready(Ok(())), timeout)
                    .await
                    .is_ok()
            );
            let failure = Err(anyhow::anyhow!("bad response").context("decode model catalog"));
            let error = await_bounded(std::future::ready(failure), timeout)
                .await
                .unwrap_err();
            assert!(matches!(error, ModelCatalogRefreshError::Failed(_)));
            assert_eq!(format!("{error:#}"), "decode model catalog: bad response");
        });
    }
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
