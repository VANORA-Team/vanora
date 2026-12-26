//! Pi-compatible chat provider configuration from `~/.vanora/models.json`.
//!
//! This is the Rust runtime's local provider catalog. Pi owns login; literal,
//! environment-template, and command API keys use the same value syntax as Pi.

use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::runtime::{
    ModelCapabilities, ModelCost, ModelCostTier, ModelImageInputLimits, ModelImageResizeOptions,
    ModelInputLimits, ModelRecord, PromptCacheLifetimes, ProviderKind, fetch_radius_gateway_config,
    model_catalog::{
        RemoteCatalogRefreshOptions, RemoteModelCatalogClient, TypedProviderCatalog, chat_models,
        configure_provider_models, merge_provider_models, parse_remote_model_catalog_cache,
        personalize_openrouter_catalog, replace_account_catalog,
        replace_dynamic_provider_classifier_models, replace_dynamic_provider_image_models,
        replace_dynamic_provider_models,
    },
    provider::{ProviderApi, provider_spec},
    radius_gateway_classifier_models, radius_gateway_image_models, radius_gateway_models,
    radius_typed_models_store_entry,
    storage::cache,
};

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelsFile {
    #[serde(
        rename = "$schema",
        default,
        deserialize_with = "deserialize_non_null_option"
    )]
    _schema: Option<String>,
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
    rank: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    label: Option<String>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    api: Option<String>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    base_url: Option<String>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    reasoning: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    default_thinking_level: Option<String>,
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
    rank: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    label: Option<String>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    reasoning: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_non_null_option")]
    default_thinking_level: Option<String>,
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
    /// File resolution and errors match [`Self::load_default`].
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
    pub fn load(path: Option<PathBuf>) -> Result<Self> {
        Self::load_shared(path).map(Arc::unwrap_or_clone)
    }

    /// Read a new configuration snapshot that callers can share.
    pub fn load_shared(path: Option<PathBuf>) -> Result<Arc<Self>> {
        let Some(path) = path else {
            return Ok(Arc::new(Self::default()));
        };
        let contents = match fs::read_to_string(&path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Arc::new(Self::default()));
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("read model configuration {}", path.display()));
            }
        };
        Self::parse(&path, &contents).map(Arc::new)
    }

    fn parse(path: &Path, contents: &str) -> Result<Self> {
        let contents = contents.strip_prefix('\u{feff}').unwrap_or(contents);
        let contents = strip_json_comments(contents);
        let file: ModelsFile = serde_json::from_str(&contents)
            .with_context(|| format!("parse model configuration {}", path.display()))?;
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

        configure_provider_models(id, models.clone(), spec.is_some());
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
        let mut models = match self.provider_kind(id)? {
            Some(provider) => provider
                .configured_runtime()
                .map(|runtime| runtime.models.clone())
                .unwrap_or_else(|| chat_models(id)),
            None => Vec::new(),
        };
        if id == "openai-codex" {
            crate::runtime::provider::codex_tiers::apply(&mut models, None, None);
        }
        Ok(models)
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
            validate_default_thinking_level(
                provider_id,
                &definition.id,
                definition.default_thinking_level.as_deref(),
            )?;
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
            validate_default_thinking_level(
                provider_id,
                model_id,
                override_config.default_thinking_level.as_deref(),
            )?;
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

impl ModelRecord {
    /// The provider's preference among similar models. Lower ranks come first.
    pub fn rank(&self) -> i64 {
        self.extra
            .get("rank")
            .and_then(Value::as_i64)
            .unwrap_or_default()
    }

    /// A brief hint that distinguishes models with similar names in the picker.
    pub fn label(&self) -> Option<&str> {
        self.extra
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// Model-specific default thinking level declared by the catalog,
    /// `models.json`, or `/codex/models` (`default_reasoning_level`).
    pub fn declared_default_thinking_selection(&self) -> Option<crate::runtime::ThinkingSelection> {
        let raw = self
            .extra
            .get("defaultThinkingLevel")
            .or_else(|| self.extra.get("defaultReasoningLevel"))
            .or_else(|| self.extra.get("default_reasoning_level"))
            .and_then(Value::as_str)?
            .trim()
            .to_ascii_lowercase();
        match raw.as_str() {
            "off" | "none" => Some(crate::runtime::ThinkingSelection::Off),
            "minimal" => Some(crate::runtime::ThinkingSelection::Level(
                crate::runtime::ThinkingLevel::Minimal,
            )),
            "low" => Some(crate::runtime::ThinkingSelection::Level(
                crate::runtime::ThinkingLevel::Low,
            )),
            "medium" => Some(crate::runtime::ThinkingSelection::Level(
                crate::runtime::ThinkingLevel::Medium,
            )),
            "high" => Some(crate::runtime::ThinkingSelection::Level(
                crate::runtime::ThinkingLevel::High,
            )),
            "xhigh" => Some(crate::runtime::ThinkingSelection::Level(
                crate::runtime::ThinkingLevel::Xhigh,
            )),
            "max" => Some(crate::runtime::ThinkingSelection::Level(
                crate::runtime::ThinkingLevel::Max,
            )),
            "persistent" => Some(crate::runtime::ThinkingSelection::Level(
                crate::runtime::ThinkingLevel::Persistent,
            )),
            _ => None,
        }
    }

    /// This model's default non-persistent thinking selection, normalized to
    /// its supported levels. Falls back to `medium` (or `off` for non-reasoning
    /// models) when the model does not declare its own default.
    pub fn default_non_persistent_thinking_selection(&self) -> crate::runtime::ThinkingSelection {
        if !self.capabilities.reasoning {
            return crate::runtime::ThinkingSelection::Off;
        }
        let target = self
            .declared_default_thinking_selection()
            .filter(|selection| {
                *selection
                    != crate::runtime::ThinkingSelection::Level(
                        crate::runtime::ThinkingLevel::Persistent,
                    )
            })
            .unwrap_or(crate::runtime::ThinkingSelection::Level(
                crate::runtime::ThinkingLevel::Medium,
            ));
        let level_name =
            crate::runtime::model_selection::thinking_selection_level_name(target).unwrap_or("off");
        let supported = crate::runtime::model_selection::supported_thinking_levels(self);
        let clamped = crate::runtime::model_selection::clamp_thinking_level(level_name, &supported);
        crate::runtime::model_selection::thinking_selection_from_name(clamped)
    }

    pub(crate) fn default_non_persistent_thinking_level(
        &self,
    ) -> Option<crate::runtime::ThinkingLevel> {
        match self.default_non_persistent_thinking_selection() {
            crate::runtime::ThinkingSelection::Level(level) => Some(level),
            crate::runtime::ThinkingSelection::Unspecified
            | crate::runtime::ThinkingSelection::Off => None,
        }
    }
}

// Keep these in the same flattened fields used for remote model metadata,
// including across RPC serialization and catalog cache round trips.
fn set_model_presentation(
    extra: &mut BTreeMap<String, Value>,
    rank: Option<i64>,
    label: Option<&str>,
) {
    if let Some(rank) = rank {
        extra.insert("rank".into(), rank.into());
    }
    if let Some(label) = label {
        extra.insert("label".into(), label.into());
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
    set_model_presentation(&mut extra, definition.rank, definition.label.as_deref());
    if let Some(level) = &definition.default_thinking_level {
        extra.insert(
            "defaultThinkingLevel".to_owned(),
            Value::String(level.clone()),
        );
    }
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
    set_model_presentation(
        &mut model.extra,
        override_config.rank,
        override_config.label.as_deref(),
    );
    if let Some(name) = &override_config.name {
        model.name = name.clone();
    }
    if let Some(reasoning) = override_config.reasoning {
        model.capabilities.reasoning = reasoning;
    }
    if let Some(level) = &override_config.default_thinking_level {
        validate_default_thinking_level(provider_id, &model.id, Some(level))?;
        model.extra.insert(
            "defaultThinkingLevel".to_owned(),
            Value::String(level.clone()),
        );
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
                "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "persistent"
            ) {
                bail!(
                    "provider {provider_id:?}, model {model_id:?}: invalid samplingParamsByThinkingLevel key {level:?}"
                );
            }
        }
    }
    Ok(())
}

fn validate_default_thinking_level(
    provider_id: &str,
    model_id: &str,
    level: Option<&str>,
) -> Result<()> {
    if let Some(level) = level
        && !matches!(
            level,
            "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "persistent"
        )
    {
        bail!(
            "provider {provider_id:?}, model {model_id:?}: invalid defaultThinkingLevel {level:?}"
        );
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
                "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "persistent"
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
    let metadata = refresh_provider_model_catalog_inner(
        provider_id,
        credential,
        base_url,
        &mut report_warning,
    );
    if provider_id != "openai-codex" {
        return await_bounded(metadata, timeout).await;
    }
    // The account-specific tier lookup shares the refresh deadline with the public catalog.
    let (result, speeds) = tokio::join!(
        await_bounded(metadata, timeout),
        await_bounded(
            crate::runtime::provider::codex_tiers::refresh(credential, base_url),
            timeout
        ),
    );
    if let Err(error) = speeds {
        report_warning(format!("Cannot refresh Codex speeds: {error:#}"));
    }
    result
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

fn cached_catalog(
    path: &Path,
    provider: &str,
    report_warning: &mut impl FnMut(String),
) -> Option<crate::runtime::model_catalog::RemoteModelCatalogCache> {
    match cache::catalog(path, provider).and_then(|value| {
        value
            .map(|value| parse_remote_model_catalog_cache(provider, value))
            .transpose()
    }) {
        Ok(catalog) => catalog,
        Err(error) => {
            report_warning(format!(
                "cannot read cached model catalog for {provider}: {error:#}"
            ));
            None
        }
    }
}

/// Restore cached remote provider model overlays from the local cache database
/// without performing any network requests.
///
/// Called during startup before model selection so cached dynamic catalogs (including
/// Radius gateway models and newer pi.dev metadata overlays) are available immediately.
pub fn restore_cached_model_catalogs() {
    let Ok(data_dir) = crate::runtime::resolve_agent_dir() else {
        return;
    };
    if let Err(error) = restore_model_catalogs_at(&cache::path(&data_dir)) {
        log::warn!("vanora: cannot restore model catalogs: {error:#}");
    }
}

fn restore_model_catalogs_at(path: &Path) -> Result<()> {
    let Some(connection) = cache::open_existing(path)? else {
        return Ok(());
    };
    let mut query = connection.prepare(
        "SELECT provider, payload FROM model_catalogs WHERE credential_scope = '' ORDER BY provider",
    )?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let provider_id: String = row.get(0)?;
        if !has_shared_catalog(&provider_id) {
            continue;
        }
        let payload: String = row.get(1)?;
        let Ok(stored) = serde_json::from_str(&payload)
            .map_err(anyhow::Error::from)
            .and_then(|value| parse_remote_model_catalog_cache(&provider_id, value))
        else {
            continue;
        };
        publish_cached_catalog(&provider_id, stored, None);
    }
    Ok(())
}

/// Read a provider's cached catalog again for a chat model that is not in the published one, and
/// return whether it is there now.
///
/// Every Vanora process refreshes catalogs for itself. A terminal can offer a model that the Core
/// has not read about yet, because the Core started before the terminal saved its catalog.
pub(crate) fn reload_cached_model(provider_id: &str, model_id: &str) -> bool {
    if !has_shared_catalog(provider_id) {
        return false;
    }
    let Ok(data_dir) = crate::runtime::resolve_agent_dir() else {
        return false;
    };
    let mut report_warning = |warning: String| log::warn!("vanora: {warning}");
    cached_catalog(&cache::path(&data_dir), provider_id, &mut report_warning)
        .is_some_and(|stored| publish_cached_catalog(provider_id, stored, Some(model_id)))
}

/// Whether the cache holds one catalog of this provider for all accounts. The Vanora API keeps
/// one for each account and reads them itself.
fn has_shared_catalog(provider_id: &str) -> bool {
    provider_id != crate::runtime::provider::VANORA_PROVIDER_ID
        && provider_spec(provider_id).is_some()
}

/// Publish a cached catalog as its refresh would, and return whether that happened. With
/// `required_model`, a catalog without that chat model leaves the published one alone.
fn publish_cached_catalog(
    provider_id: &str,
    stored: crate::runtime::model_catalog::RemoteModelCatalogCache,
    required_model: Option<&str>,
) -> bool {
    let is_radius = provider_id == "radius";
    // The catalog of a local router or a gateway account replaces the bundled one.
    let authoritative = provider_id == crate::runtime::provider::llama_cpp::ID
        || (is_radius && stored.last_modified.is_none() && stored.etag.is_none());
    let (models, images, classifiers) = if authoritative {
        (stored.models, stored.images, stored.classifiers)
    } else if is_radius {
        return false;
    } else {
        let local_generated_at_ms = RemoteCatalogRefreshOptions::default().local_generated_at_ms;
        let catalog = stored.catalog_newer_than(local_generated_at_ms);
        let models = if provider_id == "openrouter" {
            merge_provider_models(provider_id, &catalog.models)
        } else {
            catalog.models
        };
        (models, catalog.images, catalog.classifiers)
    };
    if required_model.is_some_and(|id| models.iter().all(|model| model.id != id)) {
        return false;
    }
    replace_account_catalog(provider_id, models, images, classifiers, authoritative);
    true
}

pub(crate) async fn refresh_llama_catalog(
    auth: &crate::runtime::ResolvedProviderAuth,
    report_warning: &mut impl FnMut(String),
) -> Result<(), ModelCatalogRefreshError> {
    use crate::runtime::provider::llama_cpp::{ID, Router};
    await_bounded(
        async {
            let server = auth
                .base_url
                .as_deref()
                .context("configure LLAMA_BASE_URL or log in to llama.cpp")?;
            let router = Router::new(server, Some(&auth.api_key))?;
            let path = crate::runtime::resolve_agent_dir()
                .ok()
                .map(|dir| cache::path(&dir));
            let stored = path
                .as_deref()
                .and_then(|path| cached_catalog(path, ID, report_warning));
            let mut catalog = router.discover(stored.as_ref()).await?;
            catalog.checked_at = Some(catalog_checked_at());
            if let Some(path) = path
                && let Err(error) =
                    cache::open(&path).and_then(|conn| cache::put_catalog(&conn, ID, "", &catalog))
            {
                report_warning(format!("cannot save llama.cpp catalog: {error:#}"));
            }
            replace_account_catalog(
                ID,
                catalog.models,
                catalog.images,
                catalog.classifiers,
                true,
            );
            Ok(())
        },
        std::time::Duration::from_millis(MODEL_CATALOG_REFRESH_TIMEOUT_MS),
    )
    .await
}

async fn refresh_provider_model_catalog_inner(
    provider_id: &str,
    credential: Option<&str>,
    base_url: Option<&str>,
    report_warning: &mut impl FnMut(String),
) -> Result<()> {
    if provider_id == crate::runtime::provider::llama_cpp::ID {
        let auth = crate::runtime::resolve_provider_auth(
            provider_id.parse()?,
            credential.map(str::to_owned),
            base_url,
            false,
        )
        .await?;
        return refresh_llama_catalog(&auth, report_warning)
            .await
            .map_err(Into::into);
    }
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
    let path = cache::path(&data_dir);
    let stored = cached_catalog(&path, provider_id, report_warning);

    let result = RemoteModelCatalogClient::default()
        .refresh_provider(
            provider_id,
            stored.as_ref(),
            RemoteCatalogRefreshOptions::default(),
        )
        .await;
    let (catalog, result) = match result {
        Ok(refresh) => {
            if let Some(catalog) = refresh.cache
                && let Err(error) = cache::open(&path).and_then(|connection| {
                    cache::put_catalog(&connection, provider_id, "", &catalog)
                })
            {
                report_warning(format!("cannot save model catalog cache: {error:#}"));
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
    let path = crate::runtime::resolve_agent_dir()
        .ok()
        .map(|directory| cache::path(&directory));
    let stored = path
        .as_deref()
        .and_then(|path| cached_catalog(path, "radius", report_warning))
        .filter(|catalog| catalog.last_modified.is_none() && catalog.etag.is_none());
    let authoritative = stored.is_some() || !use_bundled_catalog;
    let (models, images, classifiers) = stored
        .map(|catalog| (catalog.models, catalog.images, catalog.classifiers))
        .unwrap_or_default();
    replace_account_catalog("radius", models, images, classifiers, authoritative);

    if credential.is_none_or(str::is_empty) {
        return Ok(());
    }

    let config = fetch_radius_gateway_config(gateway, credential).await?;
    let models = radius_gateway_models("radius", &config);
    let images = radius_gateway_image_models("radius", &config);
    let classifiers = radius_gateway_classifier_models("radius", &config);
    replace_account_catalog(
        "radius",
        models.clone(),
        images.clone(),
        classifiers.clone(),
        true,
    );
    if let Some(path) = path {
        let entry =
            radius_typed_models_store_entry(&models, &images, &classifiers, catalog_checked_at());
        if let Err(error) = cache::open(&path)
            .and_then(|connection| cache::put_catalog(&connection, "radius", "", &entry))
        {
            report_warning(format!("cannot save Radius model catalog cache: {error:#}"));
        }
    }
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

fn catalog_checked_at() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod model_config_tests {
    use super::*;

    // The gateway can disable a model even while the bundled catalog still
    // lists it. Exercise startup from disk, including an ID-based lookup.
    #[test]
    fn restored_account_catalog_limits_images_and_classifiers() -> Result<()> {
        use crate::runtime::{
            classifier_models, find_classifier_model, find_image_model, image_models,
        };
        let directory = tempfile::tempdir()?;
        let path = cache::path(directory.path());
        let mut images = image_models(Some("radius"));
        let mut classifiers = classifier_models(Some("radius"));
        let removed_image = images.pop().unwrap();
        let removed_classifier = classifiers.pop().unwrap();
        let entry =
            radius_typed_models_store_entry(&chat_models("radius"), &images, &classifiers, 42);
        cache::put_catalog(&cache::open(&path)?, "radius", "", &entry)?;
        restore_model_catalogs_at(&path)?;
        let found_image = find_image_model("radius", &removed_image.id);
        let found_classifier = find_classifier_model("radius", &removed_classifier.id);
        let available_images = image_models(Some("radius"));
        let available_classifiers = classifier_models(Some("radius"));
        replace_account_catalog("radius", Vec::new(), Vec::new(), Vec::new(), false);
        assert!(found_image.is_none() && found_classifier.is_none());
        assert_eq!(available_images, images);
        assert_eq!(available_classifiers, classifiers);
        Ok(())
    }

    // A terminal refreshes catalogs while the Core that it talks to keeps running. Published
    // catalogs are process-wide, so this test needs a process and a user directory of its own.
    #[tokio::test]
    async fn a_model_saved_by_another_process_can_be_selected() -> Result<()> {
        let directory = tempfile::tempdir()?;
        if env::var_os("VANORA_TEST_SAVED_MODEL").is_none() {
            let result = std::process::Command::new(env::current_exe()?)
                .arg("a_model_saved_by_another_process_can_be_selected")
                .env("VANORA_TEST_SAVED_MODEL", "1")
                .env("VANORA_AGENT_DIR", directory.path())
                .output()?;
            assert!(result.status.success(), "{result:?}");
            return Ok(());
        }

        let config = ModelConfig::load_default_shared()?;
        let select = || {
            crate::runtime::model_selection::configured_model_for_selection(
                &config,
                "openai",
                "gpt-saved-later",
                Some("test-key".to_owned()),
                None,
                true,
            )
        };
        assert!(select().await.is_err());

        let mut model = chat_models("openai")
            .pop()
            .context("bundled OpenAI models")?;
        model.id = "gpt-saved-later".to_owned();
        let saved = crate::runtime::model_catalog::RemoteModelCatalogCache {
            models: vec![model],
            last_modified: Some(RemoteCatalogRefreshOptions::default().local_generated_at_ms + 1),
            ..Default::default()
        };
        let path = cache::path(&crate::runtime::resolve_agent_dir()?);
        cache::put_catalog(&cache::open(&path)?, "openai", "", &saved)?;
        let (_, selected, _) = select().await?;
        assert_eq!(selected.id, "gpt-saved-later");
        Ok(())
    }

    fn write_models(contents: &str) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut file, contents.as_bytes()).unwrap();
        file
    }

    // Loading and resolving together catches a dropped rank in either model definitions
    // or overrides. A plain alias-only fixture would select the draft model here.
    #[test]
    fn ranked_models_prefer_the_preset_during_scope_resolution() -> Result<()> {
        let file = write_models(
            r#"{
                "providers": {
                    "local": {
                        "api": "openai-completions",
                        "apiKey": "fixture-key",
                        "baseUrl": "http://127.0.0.1:9/v1",
                        "models": [
                            {"id": "qwen-draft", "rank": 1, "label": "draft"},
                            {"id": "qwen-20260930", "rank": 2}
                        ],
                        "modelOverrides": {
                            "qwen-20260930": {"rank": 0, "label": "preset"}
                        }
                    }
                }
            }"#,
        );
        let config = ModelConfig::load(Some(file.path().to_path_buf()))?;
        let models = config.chat_models("local")?;
        assert!(config.warnings().is_empty(), "{:?}", config.warnings());
        let scope = crate::runtime::resolve_model_scope(
            &["local/qwen".to_owned(), "qwen-draft".to_owned()],
            &models,
        );
        let ids: Vec<_> = scope.models.iter().map(|m| m.model_id.as_str()).collect();
        assert_eq!(ids, ["qwen-20260930", "qwen-draft"]);
        for (id, label) in [("qwen-draft", "draft"), ("qwen-20260930", "preset")] {
            let model = models.iter().find(|m| m.id == id).unwrap();
            assert_eq!(model.to_pi_model_value()?["label"], label);
        }
        Ok(())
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
    fn failed_parse_reports_the_same_error_on_every_load() {
        let file = write_models("{\"providers\": {");
        let first = ModelConfig::load(Some(file.path().to_path_buf())).unwrap_err();
        let second = ModelConfig::load(Some(file.path().to_path_buf())).unwrap_err();
        assert_eq!(first.to_string(), second.to_string());
        assert!(second.to_string().contains("parse model configuration"));
    }

    #[cfg(unix)]
    #[test]
    fn model_config_observes_rewrites_with_unchanged_size_and_mtime() {
        const FIRST: &str = r#"{"providers":{"aa":{"api":"openai-completions","baseUrl":"http://127.0.0.1:9/v1","models":[{"id":"m"}]}}}"#;
        const SECOND: &str = r#"{"providers":{"bb":{"api":"openai-completions","baseUrl":"http://127.0.0.1:9/v1","models":[{"id":"m"}]}}}"#;

        let file = write_models(FIRST);
        let path = file.path().to_path_buf();
        let first = ModelConfig::load(Some(path.clone())).unwrap();
        assert_eq!(first.provider_ids().collect::<Vec<_>>(), ["aa"]);
        let original = std::fs::metadata(&path).unwrap().modified().unwrap();

        std::fs::write(&path, SECOND).unwrap();
        let handle = std::fs::File::options().write(true).open(&path).unwrap();
        handle.set_modified(original).unwrap();
        let changed = ModelConfig::load(Some(path)).unwrap();
        assert_eq!(changed.provider_ids().collect::<Vec<_>>(), ["bb"]);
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
