//! Static and dynamically discovered chat model metadata following Pi's catalog sources.
//!
//! Static entries contain only models declared in checked-in Pi sources. Runtime
//! discovery lives in [`discovery`] and follows Pi's provider catalog endpoint;
//! the individual build-time feeds are not guessed or synthesized here.

use std::collections::BTreeMap;
use std::sync::{OnceLock, RwLock};

use crate::classifier::ClassifierModel;
use crate::images::ImagesModel;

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

/// All statically known chat models in Pi's checked-in provider catalog sources.
///
/// Provider and model identifiers are unique as a pair. Entries returned here are
/// independent of live model-listing services and can be serialized as JSON.
pub fn static_models() -> &'static [ModelRecord] {
    static MODELS: OnceLock<Vec<ModelRecord>> = OnceLock::new();
    MODELS.get_or_init(build_static_models)
}

/// Find a statically declared model by its exact provider and model id.
pub fn find_static_model(provider: &str, id: &str) -> Option<&'static ModelRecord> {
    static_models()
        .iter()
        .find(|model| model.provider == provider && model.id == id)
}

/// Publish one provider's already freshness-filtered remote catalog snapshot.
///
/// Replacing a provider entry is atomic: each request sees either the previous
/// snapshot or the new one, never a partially merged list. The caller is
/// responsible for applying the Pi `lastModified > localGeneratedAt` rule
/// before publishing. Static entries remain the fallback whenever a remote
/// snapshot does not contain a model.
pub fn replace_dynamic_provider_models(provider: &str, models: Vec<ModelRecord>) {
    let mut by_id = BTreeMap::new();
    for model in models
        .into_iter()
        .filter(|model| model.provider == provider)
    {
        by_id.insert(model.id.clone(), model);
    }
    let snapshots = dynamic_provider_snapshots();
    let mut snapshots = snapshots
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    snapshots.insert(provider.to_owned(), by_id.into_values().collect());
}

/// Publish one provider's already freshness-filtered remote image catalog.
///
/// Replacing the provider entry is atomic. Entries from another provider are
/// ignored, and lookup falls back to no model because this crate currently has
/// no bundled image model catalog.
pub fn replace_dynamic_provider_image_models(provider: &str, models: Vec<ImagesModel>) {
    let mut by_id = BTreeMap::new();
    for model in models
        .into_iter()
        .filter(|model| model.provider == provider)
    {
        by_id.insert(model.id.clone(), model);
    }
    let snapshots = dynamic_provider_image_snapshots();
    let mut snapshots = snapshots
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    snapshots.insert(provider.to_owned(), by_id.into_values().collect());
}

/// Find a dynamically discovered image model by its exact provider and ID.
pub fn find_image_model(provider: &str, id: &str) -> Option<ImagesModel> {
    dynamic_provider_image_snapshots()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(provider)
        .and_then(|models| models.iter().find(|model| model.id == id))
        .cloned()
}

/// Publish one provider's already freshness-filtered remote classifier catalog.
///
/// Replacing the provider entry is atomic. Entries from another provider are
/// ignored, and lookup falls back to no model because this crate currently has
/// no bundled classifier model catalog.
pub fn replace_dynamic_provider_classifier_models(provider: &str, models: Vec<ClassifierModel>) {
    let mut by_id = BTreeMap::new();
    for model in models
        .into_iter()
        .filter(|model| model.provider == provider)
    {
        by_id.insert(model.id.clone(), model);
    }
    let snapshots = dynamic_provider_classifier_snapshots();
    let mut snapshots = snapshots
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    snapshots.insert(provider.to_owned(), by_id.into_values().collect());
}

/// Find a dynamically discovered classifier model by its exact provider and ID.
pub fn find_classifier_model(provider: &str, id: &str) -> Option<ClassifierModel> {
    dynamic_provider_classifier_snapshots()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(provider)
        .and_then(|models| models.iter().find(|model| model.id == id))
        .cloned()
}

/// Find a runtime model record, preferring a newer published remote overlay
/// over the bundled record with the same provider and model ID.
pub fn find_model(provider: &str, id: &str) -> Option<ModelRecord> {
    let dynamic = dynamic_provider_snapshots()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(provider)
        .and_then(|models| models.iter().find(|model| model.id == id))
        .cloned();
    dynamic.or_else(|| find_static_model(provider, id).cloned())
}

fn dynamic_provider_snapshots() -> &'static RwLock<BTreeMap<String, Vec<ModelRecord>>> {
    static SNAPSHOTS: OnceLock<RwLock<BTreeMap<String, Vec<ModelRecord>>>> = OnceLock::new();
    SNAPSHOTS.get_or_init(|| RwLock::new(BTreeMap::new()))
}

fn dynamic_provider_image_snapshots() -> &'static RwLock<BTreeMap<String, Vec<ImagesModel>>> {
    static SNAPSHOTS: OnceLock<RwLock<BTreeMap<String, Vec<ImagesModel>>>> = OnceLock::new();
    SNAPSHOTS.get_or_init(|| RwLock::new(BTreeMap::new()))
}

fn dynamic_provider_classifier_snapshots() -> &'static RwLock<BTreeMap<String, Vec<ClassifierModel>>>
{
    static SNAPSHOTS: OnceLock<RwLock<BTreeMap<String, Vec<ClassifierModel>>>> = OnceLock::new();
    SNAPSHOTS.get_or_init(|| RwLock::new(BTreeMap::new()))
}

fn build_static_models() -> Vec<ModelRecord> {
    let mut models = Vec::with_capacity(20);

    // Pi `catalog/providers/ant-ling.ts`.
    for (id, name, reasoning, input, output) in [
        ("Ling-2.6-flash", "Ling 2.6 Flash", false, 0.01, 0.02),
        ("Ling-2.6-1T", "Ling 2.6 1T", false, 0.06, 0.25),
        ("Ring-2.6-1T", "Ring 2.6 1T", true, 0.06, 0.25),
    ] {
        let mut model = chat_model(
            "ant-ling",
            id,
            name,
            "openai-completions",
            Some("https://api.ant-ling.com/v1"),
            reasoning,
            &["text"],
            262_144,
            65_536,
            known_cost(input, output, 0.0, 0.0),
        );
        model.compat = Some(serde_json::json!({
            "supportsStore": false,
            "supportsDeveloperRole": false,
            "supportsReasoningEffort": false,
            "maxTokensField": "max_tokens",
            "supportsLongCacheRetention": false,
            "supportsStrictMode": true,
            "thinkingFormat": "ant-ling"
        }));
        if reasoning {
            model.thinking_level_map = Some(thinking_map(&[
                ("off", None),
                ("minimal", None),
                ("low", None),
                ("medium", None),
                ("high", Some("high")),
                ("xhigh", Some("xhigh")),
            ]));
        }
        models.push(model);
    }

    // Pi `catalog/providers/anthropic.ts`: the checked-in explicit addition;
    // the rest of Anthropic's catalog is supplied by models.dev at generation time.
    let mut fable = chat_model(
        "anthropic",
        "claude-fable-5-2",
        "Claude Fable 5.2",
        "anthropic-messages",
        Some("https://api.anthropic.com"),
        true,
        &["text", "image"],
        1_000_000,
        128_000,
        known_cost(8.0, 40.0, 0.2, 10.0),
    );
    fable.prompt_cache = Some(PromptCacheLifetimes {
        short_seconds: Some(300),
        long_seconds: Some(3_600),
    });
    fable.input_limits = Some(ModelInputLimits {
        max_request_bytes: Some(32 * 1024 * 1024),
        images: Some(ModelImageInputLimits {
            max_per_message: None,
            max_per_request: Some(600),
            resize: None,
        }),
    });
    fable.thinking_level_map = Some(thinking_map(&[
        ("off", None),
        ("xhigh", Some("xhigh")),
        ("max", Some("max")),
    ]));
    fable.compat = Some(serde_json::json!({
        "forceAdaptiveThinking": true,
        "supportsMidConvoEffort": true,
        "supportsMidConvoSystemMessages": true,
        "supportsMidConvoToolChanges": true,
        "supportsStrictTools": true
    }));
    // Anthropic's allowedFallbackModels is filled by finalizeAll using the
    // prices of fallback rows from the dynamic models.dev catalog.
    models.push(fable);

    // Pi `catalog/providers/deepseek.ts`.
    let mut deepseek_flash = chat_model(
        "deepseek",
        "deepseek-flash",
        "DeepSeek V4.1 Flash",
        "openai-completions",
        Some("https://api.deepseek.com"),
        true,
        &["text", "image"],
        1_000_000,
        384_000,
        known_cost(0.3, 1.2, 0.006, 0.0),
    );
    deepseek_flash.thinking_level_map = Some(thinking_map(&[
        ("minimal", None),
        ("low", Some("low")),
        ("medium", None),
        ("high", Some("high")),
        ("max", Some("max")),
    ]));
    deepseek_flash.compat = Some(serde_json::json!({
        "supportsStore": false,
        "supportsDeveloperRole": false,
        "maxTokensField": "max_tokens",
        "supportsStrictMode": true,
        "requiresReasoningContentOnAssistantMessages": true,
        "thinkingFormat": "deepseek"
    }));
    models.push(deepseek_flash);

    let mut deepseek_pro = chat_model(
        "deepseek",
        "deepseek-v4-pro",
        "DeepSeek V4 Pro",
        "openai-completions",
        Some("https://api.deepseek.com"),
        true,
        &["text"],
        1_000_000,
        384_000,
        known_cost(1.32, 3.96, 0.044, 0.0),
    );
    deepseek_pro.thinking_level_map = Some(thinking_map(&[
        ("minimal", None),
        ("low", None),
        ("medium", None),
        ("high", Some("high")),
        ("max", Some("max")),
    ]));
    deepseek_pro.compat = Some(serde_json::json!({
        "supportsStore": false,
        "supportsDeveloperRole": false,
        "maxTokensField": "max_tokens",
        "supportsStrictMode": true,
        "requiresReasoningContentOnAssistantMessages": true,
        "thinkingFormat": "deepseek",
        "supportsMidConvoSystemMessages": true
    }));
    models.push(deepseek_pro.clone());

    // Pi `catalog/providers/azure.ts` derives these from static source records.
    // Other OpenAI-derived Azure rows depend on models.dev and are not included.
    let mut azure_gpt5_chat_latest = chat_model(
        "azure",
        "gpt-5-chat-latest",
        "GPT-5 Chat Latest",
        "azure-openai-responses",
        None,
        false,
        &["text", "image"],
        128_000,
        16_384,
        known_cost(1.25, 10.0, 0.125, 0.0),
    );
    azure_gpt5_chat_latest.thinking_level_map = Some(thinking_map(&[("off", None)]));
    azure_gpt5_chat_latest.compat = Some(serde_json::json!({
        "supportsOpenAIGrammarTools": true
    }));
    models.push(azure_gpt5_chat_latest);

    // Azure also resells DeepSeek V4 Pro at its own rates.
    let mut azure_deepseek = deepseek_pro;
    azure_deepseek.provider = "azure".to_owned();
    azure_deepseek.base_url = None;
    azure_deepseek.cost = known_cost(1.925, 3.828, 0.165, 0.0);
    azure_deepseek.thinking_level_map = Some(thinking_map(&[
        ("minimal", None),
        ("low", Some("low")),
        ("medium", Some("medium")),
        ("high", Some("high")),
        ("xhigh", None),
        ("max", None),
    ]));
    azure_deepseek.compat = Some(serde_json::json!({
        "requiresReasoningContentOnAssistantMessages": true,
        "thinkingFormat": "openai",
        "supportsDeveloperRole": false,
        "supportsMidConvoSystemMessages": true,
        "supportsLongCacheRetention": false,
        "supportsStrictMode": true
    }));
    models.push(azure_deepseek);

    // Pi `catalog/providers/github-copilot.ts`: explicit addition missing from
    // models.dev. Its fixed Copilot headers are part of the baseline record.
    let mut copilot_luna = chat_model(
        "github-copilot",
        "gpt-6-luna",
        "GPT-6 Luna",
        "openai-responses",
        Some("https://api.individual.githubcopilot.com"),
        true,
        &["text", "image"],
        1_000_000,
        128_000,
        openai_standard_cost("gpt-6-luna"),
    );
    copilot_luna.headers = BTreeMap::from([
        (
            "User-Agent".to_owned(),
            "GitHubCopilotChat/0.35.0".to_owned(),
        ),
        ("Editor-Version".to_owned(), "vscode/1.107.0".to_owned()),
        (
            "Editor-Plugin-Version".to_owned(),
            "copilot-chat/0.35.0".to_owned(),
        ),
        (
            "Copilot-Integration-Id".to_owned(),
            "vscode-chat".to_owned(),
        ),
    ]);
    copilot_luna.thinking_level_map = Some(thinking_map(&[
        ("off", Some("none")),
        ("minimal", None),
        ("low", Some("low")),
        ("medium", Some("medium")),
        ("high", Some("high")),
        ("xhigh", Some("xhigh")),
        ("max", Some("max")),
    ]));
    copilot_luna.compat = Some(serde_json::json!({
        "supportsMidConvoSystemMessages": true,
        "supportsAdditionalTools": true,
        "supportsOpenAIGrammarTools": true
    }));
    models.push(copilot_luna);

    // Pi `catalog/providers/mistral.ts`: explicit addition; remaining Mistral
    // models come from models.dev.
    let mut mistral_medium = chat_model(
        "mistral",
        "mistral-medium-3.5",
        "Mistral Medium 3.5",
        "mistral-conversations",
        Some("https://api.mistral.ai"),
        true,
        &["text", "image"],
        262_144,
        262_144,
        known_cost(1.5, 7.5, 0.0, 0.0),
    );
    mistral_medium.thinking_level_map = Some(thinking_map(&[
        ("off", Some("none")),
        ("minimal", None),
        ("low", None),
        ("medium", None),
        ("high", Some("high")),
        ("xhigh", None),
        ("max", None),
    ]));
    models.push(mistral_medium);

    // Pi `catalog/providers/openai.ts`: explicit addition; other OpenAI models
    // depend on the models.dev catalog snapshot.
    let mut gpt5_chat_latest = chat_model(
        "openai",
        "gpt-5-chat-latest",
        "GPT-5 Chat Latest",
        "openai-responses",
        Some("https://api.openai.com/v1"),
        false,
        &["text", "image"],
        128_000,
        16_384,
        known_cost(1.25, 10.0, 0.125, 0.0),
    );
    gpt5_chat_latest.thinking_level_map = Some(thinking_map(&[("off", None)]));
    gpt5_chat_latest.input_limits = Some(ModelInputLimits {
        max_request_bytes: Some(512 * 1024 * 1024),
        images: Some(ModelImageInputLimits {
            max_per_message: None,
            max_per_request: Some(1_500),
            resize: None,
        }),
    });
    gpt5_chat_latest.compat = Some(serde_json::json!({
        "supportsStrictMode": true,
        "supportsOpenAIGrammarTools": true
    }));
    models.push(gpt5_chat_latest);

    // Pi `catalog/providers/openai-codex.ts` and
    // `catalog/families/openai.ts`. Each Codex catalog model is explicit.
    for (id, name, context_window) in [
        ("gpt-6.1-sol", "GPT-6.1 Sol", 500_000),
        ("gpt-6.1-terra", "GPT-6.1 Terra", 500_000),
        ("gpt-6-astra", "GPT-6 Astra", 272_000),
        ("gpt-6-sol", "GPT-6 Sol", 272_000),
        ("gpt-6-luna", "GPT-6 Luna", 272_000),
        ("gpt-5.6-luna", "GPT-5.6 Luna", 272_000),
        ("gpt-5.6-sol", "GPT-5.6 Sol", 272_000),
        ("gpt-5.6-terra", "GPT-5.6 Terra", 272_000),
    ] {
        let mut model = chat_model(
            "openai-codex",
            id,
            name,
            "openai-codex-responses",
            Some("https://chatgpt.com/backend-api"),
            true,
            &["text", "image"],
            context_window,
            128_000,
            openai_standard_cost(id),
        );
        model.thinking_level_map = Some(codex_thinking_map(id));
        model.compat = Some(serde_json::json!({
            "supportsMidConvoSystemMessages": true,
            "supportsToolSearch": true,
            "supportsAdditionalTools": true,
            "supportsOpenAIGrammarTools": true
        }));
        models.push(model);
    }

    // Pi `catalog/providers/openrouter.ts`: aliases are static, while regular
    // OpenRouter model metadata is fetched from the live API.
    let mut auto = chat_model(
        "openrouter",
        "auto",
        "Auto",
        "openai-completions",
        Some("https://openrouter.ai/api/v1"),
        true,
        &["text", "image"],
        2_000_000,
        30_000,
        known_cost(0.0, 0.0, 0.0, 0.0),
    );
    auto.compat = Some(serde_json::json!({
        "supportsDeveloperRole": false,
        "thinkingFormat": "openrouter",
        "supportsStrictMode": true,
        "sendSessionAffinityHeaders": true
    }));
    models.push(auto);
    let mut fusion = chat_model(
        "openrouter",
        "openrouter/fusion",
        "OpenRouter: Fusion",
        "openai-completions",
        Some("https://openrouter.ai/api/v1"),
        true,
        &["text"],
        1_000_000,
        30_000,
        known_cost(0.0, 0.0, 0.0, 0.0),
    );
    fusion.compat = Some(serde_json::json!({
        "supportsDeveloperRole": false,
        "thinkingFormat": "openrouter",
        "supportsStrictMode": true,
        "sendSessionAffinityHeaders": true
    }));
    models.push(fusion);

    // Pi applies the shared resize profile to every image-capable chat model.
    for model in &mut models {
        apply_default_image_resize(model);
    }

    models.sort_by(|left, right| (&left.provider, &left.id).cmp(&(&right.provider, &right.id)));
    debug_assert_eq!(models.len(), 21);
    debug_assert!(models.iter().enumerate().all(|(index, model)| {
        models[..index]
            .iter()
            .all(|prior| prior.provider != model.provider || prior.id != model.id)
    }));
    models
}

fn chat_model(
    provider: &str,
    id: &str,
    name: &str,
    api: &str,
    base_url: Option<&str>,
    reasoning: bool,
    input_modalities: &[&str],
    context_window: u64,
    max_output_tokens: u64,
    cost: ModelCost,
) -> ModelRecord {
    ModelRecord {
        provider: provider.to_owned(),
        id: id.to_owned(),
        name: name.to_owned(),
        api: api.to_owned(),
        base_url: base_url.map(str::to_owned),
        context_window,
        max_output_tokens,
        capabilities: ModelCapabilities {
            input_modalities: input_modalities
                .iter()
                .map(|value| (*value).to_owned())
                .collect(),
            output_modalities: vec!["text".to_owned()],
            reasoning,
            tools: None,
            structured_output: None,
        },
        cost,
        thinking_level_map: None,
        prompt_cache: None,
        input_limits: None,
        headers: BTreeMap::new(),
        compat: None,
    }
}

fn known_cost(input: f64, output: f64, cache_read: f64, cache_write: f64) -> ModelCost {
    ModelCost {
        input: Some(input),
        output: Some(output),
        cache_read: Some(cache_read),
        cache_write: Some(cache_write),
        tiers: Vec::new(),
    }
}

fn unknown_cost() -> ModelCost {
    ModelCost::default()
}

fn openai_standard_cost(id: &str) -> ModelCost {
    let (input, output, cache_read, cache_write) = match id {
        "gpt-5.6-luna" => (0.2, 1.2, 0.02, 0.25),
        "gpt-5.6-sol" => (4.0, 20.0, 0.4, 5.0),
        "gpt-5.6-terra" => (2.0, 12.0, 0.2, 2.5),
        "gpt-6-astra" => (10.0, 50.0, 1.0, 12.5),
        "gpt-6-luna" => (0.1, 0.5, 0.01, 0.125),
        "gpt-6-sol" => (2.0, 10.0, 0.2, 2.5),
        "gpt-6.1-sol" => (2.0, 10.0, 0.1, 2.5),
        "gpt-6.1-terra" => (1.0, 5.0, 0.05, 1.25),
        _ => return unknown_cost(),
    };
    ModelCost {
        input: Some(input),
        output: Some(output),
        cache_read: Some(cache_read),
        cache_write: Some(cache_write),
        tiers: vec![ModelCostTier {
            input_tokens_above: 272_000,
            input: Some(input * 2.0),
            output: Some(output * 1.5),
            cache_read: Some(cache_read * 2.0),
            cache_write: Some(cache_write * 2.0),
        }],
    }
}

fn codex_thinking_map(id: &str) -> BTreeMap<String, Option<String>> {
    match id {
        "gpt-6.1-sol" | "gpt-6.1-terra" | "gpt-6-astra" | "gpt-6-sol" | "gpt-6-luna" => {
            thinking_map(&[
                (
                    "off",
                    if id == "gpt-6.1-sol" || id == "gpt-6-astra" {
                        None
                    } else {
                        Some("none")
                    },
                ),
                ("minimal", Some("low")),
                ("low", Some("low")),
                ("medium", Some("medium")),
                ("high", Some("high")),
                ("xhigh", Some("xhigh")),
                ("max", Some("max")),
            ])
        }
        _ => thinking_map(&[
            ("minimal", Some("low")),
            ("xhigh", Some("xhigh")),
            ("max", Some("max")),
        ]),
    }
}

fn apply_default_image_resize(model: &mut ModelRecord) {
    if !model
        .capabilities
        .input_modalities
        .iter()
        .any(|modality| modality == "image")
    {
        return;
    }

    let limits = model.input_limits.get_or_insert(ModelInputLimits {
        max_request_bytes: None,
        images: None,
    });
    let images = limits.images.get_or_insert(ModelImageInputLimits {
        max_per_message: None,
        max_per_request: None,
        resize: None,
    });
    if images.resize.is_none() {
        images.resize = Some(ModelImageResizeOptions {
            max_width: Some(2_000),
            max_height: Some(2_000),
            max_bytes: Some(4_718_592),
            jpeg_quality: Some(80),
        });
    }
}

fn thinking_map(entries: &[(&str, Option<&str>)]) -> BTreeMap<String, Option<String>> {
    entries
        .iter()
        .map(|(level, value)| ((*level).to_owned(), value.map(str::to_owned)))
        .collect()
}
