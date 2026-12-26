//! Static and dynamically discovered model metadata following Pi's pinned catalog.
//!
//! The bundled catalog is derived from the released pi-ai provider data. Runtime
//! discovery lives in [`discovery`] and overlays newer entries from pi.dev.

use std::collections::BTreeMap;
use std::sync::{LazyLock, OnceLock, RwLock};

use crate::runtime::classifier::ClassifierModel;
use crate::runtime::images::ImagesModel;
use serde_json::Value;

const STATIC_CATALOG_JSON: &str = include_str!(
    "pi-catalog-sha256-fa5495f05a4abc458f026bebf6c5065fa0de154791fa845701073c39d181e513.json"
);
const DEFAULT_CHAT_MODELS_JSON: &str = include_str!("default-chat-models.json");

/// Pi coding-agent's default chat model for providers that define one.
///
/// The pairs are loaded once from `default-chat-models.json` in file order.
/// Keep that order the same as `defaultModelPerProvider` in the pinned
/// `packages/coding-agent/src/core/model-resolver.ts`: it is also the global
/// preference order used when selecting an initial authenticated model.
pub static DEFAULT_CHAT_MODELS: LazyLock<Vec<(&'static str, &'static str)>> =
    LazyLock::new(load_default_chat_models);

#[derive(Deserialize)]
struct DefaultChatModel<'a> {
    provider: &'a str,
    model: &'a str,
}

fn load_default_chat_models() -> Vec<(&'static str, &'static str)> {
    serde_json::from_str::<Vec<DefaultChatModel<'static>>>(DEFAULT_CHAT_MODELS_JSON)
        .expect("bundled default chat model catalog JSON must be valid")
        .into_iter()
        .map(|entry| (entry.provider, entry.model))
        .collect()
}

/// Pi release whose model-catalog compatibility contract Vanora currently implements.
///
/// pi.dev selects a catalog revision from the Pi version in the request's
/// `User-Agent` header.
pub const PI_CATALOG_COMPAT_VERSION: &str = "1.10.0";

mod discovery;
mod openrouter;
pub use discovery::{
    DEFAULT_REMOTE_CATALOG_URL, REMOTE_CATALOG_REFRESH_INTERVAL_MS,
    REMOTE_CATALOG_REQUEST_TIMEOUT_MS, RemoteCatalogRefresh, RemoteCatalogRefreshOptions,
    RemoteCatalogRefreshState, RemoteModelCatalogCache, RemoteModelCatalogClient,
    RemoteRawTypedModel, TypedProviderCatalog, merge_provider_classifier_models,
    merge_provider_image_models, merge_provider_models, parse_provider_catalog,
    parse_remote_model_catalog_cache, parse_typed_provider_catalog,
};
pub use openrouter::personalize_openrouter_catalog;

use serde::{Deserialize, Serialize};

/// A Pi-compatible static chat model entry.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRecord {
    pub provider: String,
    pub id: String,
    pub name: String,
    pub api: String,
    /// `None` means the endpoint is provider-configured (for example, an Azure deployment).
    pub base_url: Option<String>,
    pub context_window: u64,
    #[serde(rename = "maxTokens")]
    pub max_output_tokens: u64,
    pub capabilities: ModelCapabilities,
    pub cost: ModelCost,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level_map: Option<BTreeMap<String, Option<String>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache: Option<PromptCacheLifetimes>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_limits: Option<ModelInputLimits>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Provider/API-specific compatibility data not represented by common model fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<serde_json::Value>,
    /// Catalog properties not yet represented by this Rust model type.
    ///
    /// Preserving them lets dynamic models survive cache round trips as pi-ai
    /// adds metadata without requiring a Vanora release first.
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl ModelRecord {
    /// Serialize this record as the Pi `Model` object returned by `set_model`.
    /// Vanora groups capabilities internally, while Pi exposes input
    /// modalities and reasoning as top-level fields.
    pub fn to_pi_model_value(&self) -> serde_json::Result<Value> {
        if let Some(original) = self.original_pi_catalog_entry() {
            let mut value = original.clone();
            if let Some(level) = self
                .extra
                .get("defaultThinkingLevel")
                .and_then(Value::as_str)
            {
                value["defaultThinkingLevel"] = Value::String(level.to_owned());
            }
            if self.supports_persistent() {
                value["supportsPersistent"] = Value::Bool(true);
            }
            return Ok(value);
        }

        let mut value = serde_json::to_value(self)?;
        let object = value
            .as_object_mut()
            .expect("a model record serializes as an object");
        object.remove("codexPersistentBudget");
        if self.supports_persistent() {
            object.insert("supportsPersistent".to_owned(), Value::Bool(true));
        } else {
            object.remove("supportsPersistent");
        }
        let capabilities = object
            .remove("capabilities")
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();
        object.insert(
            "reasoning".to_owned(),
            capabilities
                .get("reasoning")
                .cloned()
                .unwrap_or(Value::Bool(false)),
        );
        object.insert(
            "input".to_owned(),
            capabilities
                .get("inputModalities")
                .cloned()
                .unwrap_or_else(|| Value::Array(Vec::new())),
        );
        for field in ["baseUrl", "thinkingLevelMap", "promptCache", "inputLimits"] {
            if object.get(field).is_some_and(Value::is_null) {
                object.remove(field);
            }
        }
        Ok(value)
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCapabilities {
    pub input_modalities: Vec<String>,
    pub output_modalities: Vec<String>,
    pub reasoning: bool,
    /// `None` means the checked-in metadata did not state whether tools are supported.
    pub tools: Option<bool>,
    pub structured_output: Option<bool>,
}

/// Prices are USD per million tokens, matching Pi's `ModelCost` convention.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCost {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiers: Vec<ModelCostTier>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCostTier {
    pub input_tokens_above: u64,
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PromptCacheLifetimes {
    #[serde(rename = "short")]
    pub short_seconds: Option<u64>,
    #[serde(rename = "long")]
    pub long_seconds: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelInputLimits {
    pub max_request_bytes: Option<u64>,
    pub images: Option<ModelImageInputLimits>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelImageInputLimits {
    pub max_per_message: Option<u64>,
    pub max_per_request: Option<u64>,
    pub resize: Option<ModelImageResizeOptions>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelImageResizeOptions {
    pub max_width: Option<u64>,
    pub max_height: Option<u64>,
    pub max_bytes: Option<u64>,
    pub jpeg_quality: Option<u8>,
}

impl ModelRecord {
    /// Return this unchanged bundled model's original Pi catalog entry.
    ///
    /// The returned JSON preserves Pi-only fields that `ModelRecord` does not
    /// represent, and can be serialized with `serde_json` without losing them.
    /// The input is matched by its normalized value, so a dynamic model that is
    /// identical to a bundled entry resolves to that same original record.
    pub fn original_pi_catalog_entry(&self) -> Option<&'static serde_json::Value> {
        let catalog = static_catalog();
        catalog
            .models
            .iter()
            .any(|model| model == self)
            .then(|| raw_catalog_entry(catalog, &self.provider, &self.id, "chat"))?
    }
}

impl ImagesModel {
    /// Return this unchanged bundled image model's original Pi catalog entry.
    ///
    /// The returned JSON preserves Pi-only fields such as `inputLimits`, which
    /// are not represented by `ImagesModel` itself. Matching is by normalized
    /// value, so an identical dynamic record resolves to the bundled entry.
    pub fn original_pi_catalog_entry(&self) -> Option<&'static serde_json::Value> {
        let catalog = static_catalog();
        catalog
            .images
            .iter()
            .any(|model| model == self)
            .then(|| raw_catalog_entry(catalog, &self.provider, &self.id, "image"))?
    }
}

impl ClassifierModel {
    /// Return the original Pi catalog entry for this normalized classifier.
    /// An identical dynamic record resolves to the same bundled entry.
    pub fn original_pi_catalog_entry(&self) -> Option<&'static serde_json::Value> {
        let catalog = static_catalog();
        catalog
            .classifiers
            .iter()
            .any(|model| model == self)
            .then(|| raw_catalog_entry(catalog, &self.provider, &self.id, "classifier"))?
    }
}

/// All chat models in the bundled provider catalog.
///
/// Provider and model identifiers are unique as a pair. Entries returned here are
/// independent of live model-listing services. Use
/// [`ModelRecord::original_pi_catalog_entry`] to serialize the original Pi entry
/// with fields outside this normalized Rust type intact.
pub fn static_models() -> &'static [ModelRecord] {
    &static_catalog().models
}

/// Return the provider-specific Pi coding-agent initial model preference.
pub fn default_chat_model_id(provider: &str) -> Option<&'static str> {
    DEFAULT_CHAT_MODELS
        .iter()
        .find_map(|(candidate, model)| (*candidate == provider).then_some(*model))
}

/// Return a provider's current chat catalog, with dynamic entries overlaying
/// static entries and authoritative catalogs suppressing absent static IDs.
pub fn chat_models(provider: &str) -> Vec<ModelRecord> {
    let snapshot = dynamic_provider_snapshots()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(dynamic) = snapshot.get(provider) else {
        return static_models()
            .iter()
            .filter(|model| model.provider == provider)
            .cloned()
            .collect();
    };
    if dynamic.authoritative {
        return dynamic.models.clone();
    }

    let mut models = static_models()
        .iter()
        .filter(|model| model.provider == provider)
        .cloned()
        .collect::<Vec<_>>();
    for model in &dynamic.models {
        if let Some(existing) = models.iter_mut().find(|existing| existing.id == model.id) {
            *existing = model.clone();
        } else {
            models.push(model.clone());
        }
    }
    models
}

/// Select Pi coding-agent's initial model from an already-authenticated,
/// already-ordered candidate list. Known per-provider defaults are considered
/// first in Pi's declared preference order; only when none is available does
/// selection fall back to the first available model.
pub fn select_initial_chat_model<'a>(
    available_models: impl IntoIterator<Item = &'a ModelRecord>,
) -> Option<&'a ModelRecord> {
    let available = available_models.into_iter().collect::<Vec<_>>();
    DEFAULT_CHAT_MODELS
        .iter()
        .find_map(|(provider, id)| {
            available
                .iter()
                .find(|model| model.provider == *provider && model.id == *id)
                .copied()
        })
        .or_else(|| available.first().copied())
}

/// Return classifier models currently known to the runtime, optionally for one provider.
pub fn classifier_models(provider: Option<&str>) -> Vec<ClassifierModel> {
    let snapshots = dynamic_provider_snapshots()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut models = static_catalog()
        .classifiers
        .iter()
        .filter(|model| provider.is_none_or(|provider| model.provider == provider))
        .filter(|model| {
            !snapshots
                .get(&model.provider)
                .is_some_and(|entry| entry.authoritative)
        })
        .cloned()
        .collect::<Vec<_>>();

    for (snapshot_provider, snapshot) in snapshots.iter() {
        if provider.is_some_and(|provider| snapshot_provider != provider) {
            continue;
        }
        for model in &snapshot.classifiers {
            if let Some(existing) = models
                .iter_mut()
                .find(|existing| existing.provider == model.provider && existing.id == model.id)
            {
                *existing = model.clone();
            } else {
                models.push(model.clone());
            }
        }
    }
    models
}

/// All image models in the bundled provider catalog.
pub fn static_image_models() -> &'static [ImagesModel] {
    &static_catalog().images
}

/// Return image models currently known to the runtime, optionally for one provider.
///
/// Dynamic entries replace bundled entries with the same provider and ID in place;
/// new dynamic entries are appended in stable provider and model ID order.
pub fn image_models(provider: Option<&str>) -> Vec<ImagesModel> {
    let mut vanora = if provider.is_none_or(|id| id == crate::runtime::provider::VANORA_PROVIDER_ID)
    {
        crate::runtime::provider::vanora_image_models(None)
    } else {
        Vec::new()
    };
    let snapshots = dynamic_provider_snapshots()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut models = static_image_models()
        .iter()
        .filter(|model| provider.is_none_or(|provider| model.provider == provider))
        .filter(|model| {
            !snapshots
                .get(&model.provider)
                .is_some_and(|entry| entry.authoritative)
        })
        .cloned()
        .collect::<Vec<_>>();
    models.append(&mut vanora);
    let mut positions = models
        .iter()
        .enumerate()
        .map(|(index, model)| ((model.provider.clone(), model.id.clone()), index))
        .collect::<BTreeMap<_, _>>();

    for (snapshot_provider, snapshot) in snapshots.iter() {
        if provider.is_some_and(|provider| snapshot_provider != provider) {
            continue;
        }
        for model in &snapshot.images {
            let key = (model.provider.clone(), model.id.clone());
            if let Some(index) = positions.get(&key) {
                models[*index] = model.clone();
            } else {
                positions.insert(key, models.len());
                models.push(model.clone());
            }
        }
    }

    models
}

/// Find a statically declared model by its exact provider and model id.
pub fn find_static_model(provider: &str, id: &str) -> Option<&'static ModelRecord> {
    static_models()
        .iter()
        .find(|model| model.provider == provider && model.id == id)
}

/// Keep the last entry for duplicate IDs and publish models in stable order.
fn provider_entries<T>(
    provider: &str,
    models: Vec<T>,
    identity: impl Fn(&T) -> (&str, &str),
) -> Vec<T> {
    let mut by_id = BTreeMap::new();
    for model in models {
        let (owner, id) = identity(&model);
        if owner == provider {
            by_id.insert(id.to_owned(), model);
        }
    }
    by_id.into_values().collect()
}

/// Publish chat metadata from discovery. Missing IDs fall back to the bundled catalog.
pub fn replace_dynamic_provider_models(provider: &str, models: Vec<ModelRecord>) {
    replace_chat_models(provider, models, Some(false));
}

/// A local override of a built-in provider retains its account visibility rules.
pub(super) fn configure_provider_models(provider: &str, models: Vec<ModelRecord>, builtin: bool) {
    replace_chat_models(provider, models, (!builtin).then_some(true));
}

fn replace_chat_models(provider: &str, models: Vec<ModelRecord>, authoritative: Option<bool>) {
    let models = provider_entries(provider, models, |m| (&m.provider, &m.id));
    let mut snapshots = dynamic_provider_snapshots()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let snapshot = snapshots.entry(provider.to_owned()).or_default();
    snapshot.models = models;
    if let Some(authoritative) = authoritative {
        snapshot.authoritative = authoritative;
    }
}

/// Replace all three lists together so a gateway refresh cannot expose a
/// disabled model via another model type or a fallback to bundled metadata.
pub(super) fn replace_account_catalog(
    provider: &str,
    models: Vec<ModelRecord>,
    images: Vec<ImagesModel>,
    classifiers: Vec<ClassifierModel>,
    authoritative: bool,
) {
    let snapshot = DynamicProviderModelSnapshot {
        models: provider_entries(provider, models, |m| (&m.provider, &m.id)),
        images: provider_entries(provider, images, |m| (&m.provider, &m.id)),
        classifiers: provider_entries(provider, classifiers, |m| (&m.provider, &m.id)),
        authoritative,
    };
    dynamic_provider_snapshots()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(provider.to_owned(), snapshot);
}

/// Publish one provider's already freshness-filtered remote image catalog.
///
/// Replacing the provider entry is atomic. Entries from another provider are
/// ignored. Account catalogs can disable fallback to bundled entries.
pub fn replace_dynamic_provider_image_models(provider: &str, models: Vec<ImagesModel>) {
    let images = provider_entries(provider, models, |m| (&m.provider, &m.id));
    dynamic_provider_snapshots()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(provider.to_owned())
        .or_default()
        .images = images;
}

/// Find an image model by exact provider and ID, preferring a dynamic entry.
pub fn find_image_model(provider: &str, id: &str) -> Option<ImagesModel> {
    if provider == crate::runtime::provider::VANORA_PROVIDER_ID {
        return image_models(Some(provider))
            .into_iter()
            .find(|model| model.id == id);
    }
    let snapshots = dynamic_provider_snapshots()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(snapshot) = snapshots.get(provider) {
        let found = snapshot.images.iter().find(|model| model.id == id);
        if found.is_some() || snapshot.authoritative {
            return found.cloned();
        }
    }
    static_catalog()
        .images
        .iter()
        .find(|model| model.provider == provider && model.id == id)
        .cloned()
}

/// Publish one provider's already freshness-filtered remote classifier catalog.
///
/// Replacing the provider entry is atomic. Entries from another provider are
/// ignored. Account catalogs can disable fallback to bundled entries.
pub fn replace_dynamic_provider_classifier_models(provider: &str, models: Vec<ClassifierModel>) {
    let classifiers = provider_entries(provider, models, |m| (&m.provider, &m.id));
    dynamic_provider_snapshots()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(provider.to_owned())
        .or_default()
        .classifiers = classifiers;
}

/// Find a classifier model by exact provider and ID, preferring a dynamic entry.
pub fn find_classifier_model(provider: &str, id: &str) -> Option<ClassifierModel> {
    let snapshots = dynamic_provider_snapshots()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(snapshot) = snapshots.get(provider) {
        let found = snapshot.classifiers.iter().find(|model| model.id == id);
        if found.is_some() || snapshot.authoritative {
            return found.cloned();
        }
    }
    static_catalog()
        .classifiers
        .iter()
        .find(|model| model.provider == provider && model.id == id)
        .cloned()
}

/// Find a runtime model record, preferring a published dynamic record over the
/// bundled record. An authoritative provider snapshot disables static fallback
/// for IDs it does not contain.
pub fn find_model(provider: &str, id: &str) -> Option<ModelRecord> {
    let (dynamic, authoritative) = dynamic_provider_snapshots()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(provider)
        .map(|snapshot| {
            (
                snapshot.models.iter().find(|model| model.id == id).cloned(),
                snapshot.authoritative,
            )
        })
        .unwrap_or_default();
    if dynamic.is_some() || authoritative {
        return dynamic;
    }
    find_static_model(provider, id).cloned()
}

#[derive(Default)]
struct DynamicProviderModelSnapshot {
    images: Vec<ImagesModel>,
    classifiers: Vec<ClassifierModel>,
    models: Vec<ModelRecord>,
    authoritative: bool,
}

fn dynamic_provider_snapshots() -> &'static RwLock<BTreeMap<String, DynamicProviderModelSnapshot>> {
    static SNAPSHOTS: OnceLock<RwLock<BTreeMap<String, DynamicProviderModelSnapshot>>> =
        OnceLock::new();
    SNAPSHOTS.get_or_init(|| RwLock::new(BTreeMap::new()))
}

struct StaticModelCatalog {
    models: Vec<ModelRecord>,
    images: Vec<ImagesModel>,
    classifiers: Vec<ClassifierModel>,
    raw_provider_models: BTreeMap<String, Vec<serde_json::Value>>,
}

fn raw_catalog_entry(
    catalog: &'static StaticModelCatalog,
    provider: &str,
    id: &str,
    model_type: &str,
) -> Option<&'static serde_json::Value> {
    catalog
        .raw_provider_models
        .get(provider)?
        .iter()
        .find(|entry| {
            entry.get("id").and_then(serde_json::Value::as_str) == Some(id)
                && entry
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("chat")
                    == model_type
        })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PiStaticChatModel {
    provider: String,
    id: String,
    name: String,
    api: String,
    #[serde(default)]
    base_url: Option<String>,
    context_window: u64,
    #[serde(rename = "maxTokens")]
    max_output_tokens: u64,
    #[serde(default)]
    input: Vec<String>,
    #[serde(default)]
    reasoning: bool,
    #[serde(default)]
    cost: ModelCost,
    #[serde(default)]
    thinking_level_map: Option<BTreeMap<String, Option<String>>>,
    #[serde(default)]
    prompt_cache: Option<PromptCacheLifetimes>,
    #[serde(default)]
    input_limits: Option<ModelInputLimits>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    compat: Option<serde_json::Value>,
}

fn static_catalog() -> &'static StaticModelCatalog {
    static CATALOG: OnceLock<StaticModelCatalog> = OnceLock::new();
    CATALOG.get_or_init(build_static_catalog)
}

fn build_static_catalog() -> StaticModelCatalog {
    let providers =
        serde_json::from_str::<BTreeMap<String, Vec<serde_json::Value>>>(STATIC_CATALOG_JSON)
            .expect("bundled Pi model catalog JSON must be valid");
    let mut catalog = StaticModelCatalog {
        models: Vec::new(),
        images: Vec::new(),
        classifiers: Vec::new(),
        raw_provider_models: providers,
    };

    for (provider, entries) in &catalog.raw_provider_models {
        for entry in entries {
            match entry.get("type").and_then(serde_json::Value::as_str) {
                Some("image") => {
                    let model = serde_json::from_value::<ImagesModel>(entry.clone())
                        .unwrap_or_else(|error| {
                            panic!("invalid bundled image model for {provider}: {error}")
                        });
                    assert_eq!(
                        model.provider.as_str(),
                        provider.as_str(),
                        "Pi image catalog provider mismatch"
                    );
                    catalog.images.push(model);
                }
                Some("classifier") => {
                    let model = serde_json::from_value::<ClassifierModel>(entry.clone())
                        .unwrap_or_else(|error| {
                            panic!("invalid bundled classifier model for {provider}: {error}")
                        });
                    assert_eq!(
                        model.provider.as_str(),
                        provider.as_str(),
                        "Pi classifier catalog provider mismatch"
                    );
                    catalog.classifiers.push(model);
                }
                None | Some("chat") => {
                    let model = serde_json::from_value::<PiStaticChatModel>(entry.clone())
                        .unwrap_or_else(|error| {
                            panic!("invalid bundled chat model for {provider}: {error}")
                        });
                    assert_eq!(
                        model.provider.as_str(),
                        provider.as_str(),
                        "Pi chat catalog provider mismatch"
                    );
                    catalog.models.push(ModelRecord {
                        provider: model.provider,
                        id: model.id,
                        name: model.name,
                        api: model.api,
                        base_url: model.base_url,
                        context_window: model.context_window,
                        max_output_tokens: model.max_output_tokens,
                        capabilities: ModelCapabilities {
                            input_modalities: model.input,
                            // Pi's chat catalog omits output; chat models return text.
                            output_modalities: vec!["text".to_owned()],
                            reasoning: model.reasoning,
                            tools: None,
                            structured_output: None,
                        },
                        cost: model.cost,
                        thinking_level_map: model.thinking_level_map,
                        prompt_cache: model.prompt_cache,
                        input_limits: model.input_limits,
                        headers: model.headers,
                        compat: model.compat,
                        extra: BTreeMap::new(),
                    });
                }
                Some(model_type) => {
                    panic!("unsupported model type in bundled Pi catalog: {model_type}")
                }
            }
        }
    }

    catalog
        .models
        .sort_by(|left, right| (&left.provider, &left.id).cmp(&(&right.provider, &right.id)));
    catalog
        .images
        .sort_by(|left, right| (&left.provider, &left.id).cmp(&(&right.provider, &right.id)));
    catalog
        .classifiers
        .sort_by(|left, right| (&left.provider, &left.id).cmp(&(&right.provider, &right.id)));
    catalog
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize)]
    struct OwnedDefaultChatModel {
        provider: String,
        model: String,
    }

    #[test]
    fn default_chat_models_load_in_catalog_order() {
        let expected = serde_json::from_str::<Vec<OwnedDefaultChatModel>>(DEFAULT_CHAT_MODELS_JSON)
            .expect("default chat model catalog must be valid JSON")
            .into_iter()
            .map(|entry| (entry.provider, entry.model))
            .collect::<Vec<_>>();
        assert_eq!(expected.len(), 42);

        let loaded = DEFAULT_CHAT_MODELS
            .iter()
            .map(|(provider, model)| ((*provider).to_owned(), (*model).to_owned()))
            .collect::<Vec<_>>();
        assert_eq!(
            loaded, expected,
            "default chat models must load from catalog data in file order"
        );

        assert_eq!(default_chat_model_id("anthropic"), Some("claude-opus-5-5"));
        assert_eq!(default_chat_model_id("not-a-provider"), None);
    }
}
