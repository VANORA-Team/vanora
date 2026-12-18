//! Model, thinking-level, and agent-setting selection helpers.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;

use crate::runtime::model_catalog::{self, ModelRecord};
use crate::runtime::provider;
use crate::runtime::{
    AgentEvent, ConfiguredProviderModels, EntryId, ModelConfig, ModelCycleDirection, ModelSpeed,
    PendingSwitchHandle, Persistence, ProviderApi, ProviderKind, ProviderRequestOptions,
    ResolvedProviderAuth, RuntimeProviderOverrides, ScopedModel, SessionDefaults, SubagentConfig,
    ThinkingLevel, ThinkingSelection, all_providers, append_session_entry,
    apply_configured_model_auth, configured_chat_models_with_config, model_info_with_speed,
    selected_model_speed,
};

const PI_THINKING_LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

pub(crate) fn supported_thinking_levels(model: &ModelRecord) -> Vec<&'static str> {
    if !model.capabilities.reasoning {
        return vec!["off"];
    }

    PI_THINKING_LEVELS
        .into_iter()
        .filter(|level| {
            let mapped = model
                .thinking_level_map
                .as_ref()
                .and_then(|levels| levels.get(*level));
            if matches!(mapped, Some(None)) {
                return false;
            }
            if matches!(*level, "xhigh" | "max") {
                return matches!(mapped, Some(Some(_)));
            }
            true
        })
        .chain(model.supports_persistent().then_some("persistent"))
        .collect()
}

/// Advance the active model's thinking level in Pi's supported-level order,
/// wrapping after the last level. Returns `None` when the model does not
/// advertise reasoning support.
pub(crate) fn next_thinking_level(
    model: Option<&ModelRecord>,
    current: Option<ThinkingLevel>,
) -> Option<&'static str> {
    let model = model?;
    if !model.capabilities.reasoning {
        return None;
    }
    let mut levels = supported_thinking_levels(model);
    // Cycling is for ranked levels. Entering Persistent always requires an explicit choice.
    levels.retain(|level| *level != "persistent");
    if levels.is_empty() {
        return None;
    }
    let current = current.map(thinking_level_name).unwrap_or("off");
    let current_index = levels.iter().position(|level| *level == current);
    let next_index = current_index.map_or(0, |index| (index + 1) % levels.len());
    Some(levels[next_index])
}

pub(crate) fn scoped_model_cycle_index(
    scoped_models: &[ScopedModel],
    current_provider: &str,
    current_model: &str,
    direction: ModelCycleDirection,
) -> Option<usize> {
    let current_index = scoped_models
        .iter()
        .position(|scoped| scoped.provider == current_provider && scoped.model_id == current_model);
    model_cycle_index(scoped_models.len(), current_index, direction)
}

pub(crate) fn model_cycle_index(
    model_count: usize,
    current_index: Option<usize>,
    direction: ModelCycleDirection,
) -> Option<usize> {
    match (model_count, current_index) {
        (0, _) => None,
        (1, Some(_)) => None,
        (_, Some(index)) => Some(match direction {
            ModelCycleDirection::Forward => (index + 1) % model_count,
            ModelCycleDirection::Backward => (index + model_count - 1) % model_count,
        }),
        (_, None) => Some(match direction {
            ModelCycleDirection::Forward => 0,
            ModelCycleDirection::Backward => model_count - 1,
        }),
    }
}

/// Resolve the next model in the session's configured cycle order.
///
/// A non-empty scope restricts cycling to its available entries and carries
/// the entry's pinned thinking level. Otherwise the full authenticated model
/// snapshot is used in provider/model order. Both directions wrap, and a
/// current model outside the list enters at the forward or backward end.
pub(crate) fn next_cycle_target(
    providers: &[ConfiguredProviderModels],
    scoped_models: &[ScopedModel],
    current_provider: &str,
    current_model: &str,
    direction: ModelCycleDirection,
) -> Option<(String, String, Option<ThinkingSelection>)> {
    if !scoped_models.is_empty() {
        let available_ids: HashSet<(&str, &str)> = providers
            .iter()
            .flat_map(|provider| {
                provider
                    .models
                    .iter()
                    .map(move |model| (provider.provider.id(), model.id.as_str()))
            })
            .collect();
        let available_scoped: Vec<ScopedModel> = scoped_models
            .iter()
            .filter(|scoped| {
                available_ids.contains(&(scoped.provider.as_str(), scoped.model_id.as_str()))
            })
            .cloned()
            .collect();
        let next_index = scoped_model_cycle_index(
            &available_scoped,
            current_provider,
            current_model,
            direction,
        )?;
        let next = &available_scoped[next_index];
        return Some((
            next.provider.clone(),
            next.model_id.clone(),
            next.thinking_level,
        ));
    }

    let models: Vec<_> = providers
        .iter()
        .flat_map(|provider| {
            provider
                .models
                .iter()
                .map(move |model| (provider.provider.id(), model))
        })
        .collect();
    let current_index = models
        .iter()
        .position(|(provider, model)| *provider == current_provider && model.id == current_model);
    let next_index = model_cycle_index(models.len(), current_index, direction)?;
    let (provider_id, next_model) = models[next_index];
    Some((provider_id.to_owned(), next_model.id.clone(), None))
}

pub(crate) fn clamp_thinking_level<'a>(requested: &str, available: &'a [&'a str]) -> &'a str {
    if let Some(level) = available.iter().find(|level| **level == requested) {
        return level;
    }
    if requested == "persistent" {
        return clamp_thinking_level("medium", available);
    }
    let Some(index) = PI_THINKING_LEVELS
        .iter()
        .position(|candidate| *candidate == requested)
    else {
        return available
            .iter()
            .copied()
            .find(|level| *level != "persistent")
            .unwrap_or("off");
    };
    PI_THINKING_LEVELS[index..]
        .iter()
        .copied()
        .find(|candidate| available.contains(candidate))
        .or_else(|| {
            PI_THINKING_LEVELS[..index]
                .iter()
                .rev()
                .copied()
                .find(|candidate| available.contains(candidate))
        })
        .unwrap_or("off")
}

/// Model identity selected by the active session branch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PersistedModelSelection {
    pub provider: String,
    pub model_id: String,
    pub api: Option<String>,
    pub from_model_change: bool,
}

/// Read the active branch's model selection, falling back to the session's
/// creation metadata for sessions written before model-change entries existed.
pub fn persisted_model_selection(
    snapshot: &crate::runtime::storage::transcript::SessionSnapshot,
) -> Result<Option<PersistedModelSelection>> {
    if let Some(entry) = snapshot
        .active_branch()?
        .into_iter()
        .rev()
        .find(|entry| entry.kind == "model_change")
    {
        let provider = entry
            .data
            .get("provider")
            .and_then(Value::as_str)
            .with_context(|| format!("model-change entry {} has no provider", entry.id))?;
        let model_id = entry
            .data
            .get("modelId")
            .and_then(Value::as_str)
            .with_context(|| format!("model-change entry {} has no modelId", entry.id))?;
        return Ok(Some(PersistedModelSelection {
            provider: provider.to_owned(),
            model_id: model_id.to_owned(),
            api: entry
                .data
                .get("api")
                .and_then(Value::as_str)
                .map(str::to_owned),
            from_model_change: true,
        }));
    }

    let metadata = &snapshot.metadata.0;
    let (Some(provider), Some(model_id)) = (
        metadata.get("provider").and_then(Value::as_str),
        metadata.get("model").and_then(Value::as_str),
    ) else {
        return Ok(None);
    };
    Ok(Some(PersistedModelSelection {
        provider: provider.to_owned(),
        model_id: model_id.to_owned(),
        api: metadata
            .get("api")
            .and_then(Value::as_str)
            .map(str::to_owned),
        from_model_change: false,
    }))
}

pub(crate) fn model_info_value(
    model: Option<&ModelRecord>,
    provider: &str,
    model_id: &str,
    api_override: Option<&str>,
    credential_type: Option<&str>,
) -> Result<Value> {
    let mut value = match model {
        Some(model) => model.to_pi_model_value()?,
        None => serde_json::json!({
            "id": model_id,
            "name": model_id,
            "provider": provider,
        }),
    };
    if let Some(object) = value.as_object_mut() {
        if let Some(api) = api_override {
            object.insert("api".to_owned(), Value::String(api.to_owned()));
        }
        // Pi's model value has no credential field; the session adds the kind
        // of credential it resolved so frontends can mark subscriptions.
        if let Some(credential_type) = credential_type {
            object.insert(
                "credentialType".to_owned(),
                Value::String(credential_type.to_owned()),
            );
        }
    }
    Ok(value)
}

/// Credential kind in use for `provider_id`, when it can be determined.
///
/// An explicit API-key override replaces stored credentials and nothing records
/// its kind, so it stays unknown instead of being guessed. Otherwise the kind
/// the auth resolver reported wins, and the credential store supplies it when
/// the resolver reported none.
pub(crate) fn session_credential_type(
    provider_id: &str,
    has_explicit_api_key: bool,
    resolved: Option<&str>,
) -> Result<Option<String>> {
    if has_explicit_api_key {
        return Ok(None);
    }
    if let Some(resolved) = resolved {
        return Ok(Some(resolved.to_owned()));
    }
    provider::stored_credential_type(provider_id)
}

pub(crate) fn apply_thinking_selection(
    options: &mut ProviderRequestOptions,
    selection: ThinkingSelection,
    configured_reasoning: Option<ThinkingLevel>,
) {
    options.persistent = selection == ThinkingSelection::Persistent;
    options.reasoning = match selection {
        ThinkingSelection::Unspecified => configured_reasoning,
        ThinkingSelection::Off | ThinkingSelection::Persistent => None,
        ThinkingSelection::Level(level) => Some(level),
    };
}

pub(crate) fn thinking_selection_from_name(name: &str) -> ThinkingSelection {
    match name {
        "off" => ThinkingSelection::Off,
        "persistent" => ThinkingSelection::Persistent,
        "minimal" => ThinkingSelection::Level(ThinkingLevel::Minimal),
        "low" => ThinkingSelection::Level(ThinkingLevel::Low),
        "medium" => ThinkingSelection::Level(ThinkingLevel::Medium),
        "high" => ThinkingSelection::Level(ThinkingLevel::High),
        "xhigh" => ThinkingSelection::Level(ThinkingLevel::Xhigh),
        "max" => ThinkingSelection::Level(ThinkingLevel::Max),
        _ => unreachable!("Pi thinking level helper returned a known level"),
    }
}

pub(crate) fn normalized_thinking_selection(
    selection: ThinkingSelection,
    model: Option<&ModelRecord>,
) -> ThinkingSelection {
    let Some(level) = thinking_selection_level_name(selection) else {
        return selection;
    };
    let supported = model
        .map(supported_thinking_levels)
        .unwrap_or_else(|| vec!["off"]);
    let level = clamp_thinking_level(level, &supported);
    thinking_selection_from_name(level)
}

pub(crate) fn model_record_for_identity(
    provider_id: &str,
    model_id: &str,
) -> Result<Option<ModelRecord>> {
    let model_config = ModelConfig::load_default_shared()?;
    if let Some(model) = model_config
        .chat_models(provider_id)?
        .into_iter()
        .find(|model| model.id == model_id)
    {
        return Ok(Some(model));
    }
    Ok(model_catalog::find_model(provider_id, model_id))
}

pub(crate) fn provider_env_value(
    options: &ProviderRequestOptions,
    names: &[&str],
) -> Option<String> {
    options
        .env
        .as_ref()
        .and_then(|values| names.iter().find_map(|name| values.get(*name)))
        .filter(|value| !value.is_empty())
        .cloned()
}

pub(crate) fn merge_provider_request_options(
    previous: &ProviderRequestOptions,
    provider_auth: ProviderRequestOptions,
) -> ProviderRequestOptions {
    let mut merged = previous.clone();
    merged.api_key = provider_auth.api_key;
    merged.bearer_token = provider_auth.bearer_token;
    merged.env = provider_auth.env;
    merged.headers = provider_auth.headers;
    merged
}

/// A missing provider, credential or catalog entry can be repaired by choosing
/// another model. Network and storage failures must retain their own errors.
#[derive(Debug, thiserror::Error)]
#[error("{reason} {provider}/{model_id}")]
pub(crate) struct UnavailableModel {
    reason: &'static str,
    pub provider: String,
    pub model_id: String,
}

pub(crate) async fn configured_model_for_selection(
    model_config: &ModelConfig,
    provider_id: &str,
    model_id: &str,
    explicit_api_key: Option<String>,
    base_url: Option<&str>,
    allow_generic_api_key: bool,
) -> Result<(ProviderKind, ModelRecord, ResolvedProviderAuth)> {
    let available = configured_provider_for_selection(
        model_config,
        provider_id,
        model_id,
        explicit_api_key,
        base_url,
        allow_generic_api_key,
    )
    .await?;
    let model = available
        .models
        .iter()
        .find(|candidate| candidate.id == model_id)
        .cloned()
        .ok_or_else(|| UnavailableModel {
            reason: "Model not found:",
            provider: provider_id.to_owned(),
            model_id: model_id.to_owned(),
        })?;
    finish_model_selection(available, model).await
}

/// How a persisted model reference was matched against the active catalog.
///
/// A fallback is reported separately so a restore path can tell the user that
/// the recorded model is gone instead of silently changing the conversation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ModelResolution {
    Exact,
    Fallback { requested: String, resolved: String },
}

/// Resolve a persisted model reference, preferring an exact match.
///
/// The preferred model is the caller's current model for the same provider. A
/// missing exact match falls back to it, then to the provider's first available
/// model. This keeps old sessions usable when a provider renames a model while
/// still making the fallback visible to the caller.
pub(crate) fn select_model_for_persisted_reference(
    models: &[ModelRecord],
    model_id: &str,
    preferred_model_id: Option<&str>,
) -> Option<(ModelRecord, ModelResolution)> {
    if let Some(model) = models.iter().find(|candidate| candidate.id == model_id) {
        return Some((model.clone(), ModelResolution::Exact));
    }
    let fallback = preferred_model_id
        .and_then(|preferred| models.iter().find(|candidate| candidate.id == preferred))
        .or_else(|| models.first())?;
    Some((
        fallback.clone(),
        ModelResolution::Fallback {
            requested: model_id.to_owned(),
            resolved: fallback.id.clone(),
        },
    ))
}

/// Resolve a persisted model reference with the same auth and API checks as an
/// idle model switch. Only a missing model falls back; credential and catalog
/// failures retain their own errors.
pub(crate) async fn configured_model_for_persisted_selection(
    model_config: &ModelConfig,
    provider_id: &str,
    model_id: &str,
    preferred_model_id: Option<&str>,
    explicit_api_key: Option<String>,
    base_url: Option<&str>,
    allow_generic_api_key: bool,
) -> Result<(
    ProviderKind,
    ModelRecord,
    ResolvedProviderAuth,
    ModelResolution,
)> {
    let available = configured_provider_for_selection(
        model_config,
        provider_id,
        model_id,
        explicit_api_key,
        base_url,
        allow_generic_api_key,
    )
    .await?;
    let (model, resolution) =
        select_model_for_persisted_reference(&available.models, model_id, preferred_model_id)
            .ok_or_else(|| UnavailableModel {
                reason: "Model not found:",
                provider: provider_id.to_owned(),
                model_id: model_id.to_owned(),
            })?;
    let (provider, model, auth) = finish_model_selection(available, model).await?;
    Ok((provider, model, auth, resolution))
}

async fn configured_provider_for_selection(
    model_config: &ModelConfig,
    provider_id: &str,
    model_id: &str,
    explicit_api_key: Option<String>,
    base_url: Option<&str>,
    allow_generic_api_key: bool,
) -> Result<ConfiguredProviderModels> {
    let unavailable = |reason| UnavailableModel {
        reason,
        provider: provider_id.to_owned(),
        model_id: model_id.to_owned(),
    };
    let provider = model_config
        .provider_kind(provider_id)?
        .ok_or_else(|| unavailable("Unknown provider for"))?;
    // Account-specific models may only be present in the authenticated catalog.
    let configured = provider::configured_chat_models_with_auth_policy(
        Some(provider),
        None,
        explicit_api_key,
        base_url,
        Some(model_config),
        allow_generic_api_key,
        |_| {},
    )
    .await?;
    Ok(configured
        .into_iter()
        .next()
        .ok_or_else(|| unavailable("No API key for"))?)
}

async fn finish_model_selection(
    available: ConfiguredProviderModels,
    model: ModelRecord,
) -> Result<(ProviderKind, ModelRecord, ResolvedProviderAuth)> {
    let api = model.api.parse::<ProviderApi>()?;
    if !available.provider.chat_apis().contains(&api) {
        anyhow::bail!(
            "provider {} does not use chat API {api}",
            available.provider.id()
        );
    }
    // Model headers belong to the model that will receive the request, not to
    // the stale identifier a session may have recorded.
    let auth = apply_configured_model_auth(&available.provider, &model.id, available.auth).await?;
    Ok((available.provider, model, auth))
}

pub(crate) struct PreparedModelSwitch {
    pub(crate) provider: ProviderKind,
    pub(crate) api: ProviderApi,
    pub(crate) model: ModelRecord,
    pub(crate) model_id: String,
    pub(crate) model_value: Value,
    pub(crate) provider_client: provider::ProviderClient,
    pub(crate) subagent_config: SubagentConfig,
    pub(crate) request_options: ProviderRequestOptions,
    pub(crate) configured_reasoning: Option<ThinkingLevel>,
    pub(crate) credential_type: Option<String>,
}

pub(crate) async fn prepare_model_switch(
    provider_id: &str,
    model_id: &str,
    request_options: &ProviderRequestOptions,
    thinking_selection: ThinkingSelection,
    runtime_provider_overrides: &HashMap<String, RuntimeProviderOverrides>,
    subagent_config: &SubagentConfig,
    allow_generic_api_key: bool,
) -> Result<PreparedModelSwitch> {
    let runtime_overrides = runtime_provider_overrides.get(provider_id);
    let explicit_api_key = runtime_overrides.and_then(|overrides| overrides.api_key.clone());
    let has_explicit_api_key = explicit_api_key.is_some();
    let base_url_override = runtime_overrides.and_then(|overrides| overrides.base_url.as_deref());
    let model_config = ModelConfig::load_default_shared()?;
    let (provider, model, auth) = configured_model_for_selection(
        &model_config,
        provider_id,
        model_id,
        explicit_api_key,
        base_url_override,
        allow_generic_api_key,
    )
    .await?;
    let credential_type = session_credential_type(
        provider.id(),
        has_explicit_api_key,
        auth.credential_type.as_deref(),
    )?;
    let api = model.api.parse::<ProviderApi>()?;
    if !provider.chat_apis().contains(&api) {
        anyhow::bail!("provider {} does not use chat API {api}", provider.id());
    }
    let base_url = base_url_override
        .map(str::to_owned)
        .or(auth.base_url.clone());
    let configured_reasoning = auth.request_options.reasoning;
    let mut request_options = merge_provider_request_options(request_options, auth.request_options);
    request_options.model_speed = None;
    apply_thinking_selection(
        &mut request_options,
        thinking_selection,
        configured_reasoning,
    );
    let project_from_auth = provider_env_value(
        &request_options,
        &["GOOGLE_CLOUD_PROJECT", "GCLOUD_PROJECT"],
    );
    let location_from_auth = provider_env_value(&request_options, &["GOOGLE_CLOUD_LOCATION"]);
    let google_cloud_project = runtime_overrides
        .and_then(|overrides| overrides.google_cloud_project.clone())
        .or(project_from_auth)
        .or_else(|| std::env::var("GOOGLE_CLOUD_PROJECT").ok())
        .or_else(|| std::env::var("GCLOUD_PROJECT").ok());
    let google_cloud_location = runtime_overrides
        .and_then(|overrides| overrides.google_cloud_location.clone())
        .or(location_from_auth)
        .or_else(|| std::env::var("GOOGLE_CLOUD_LOCATION").ok());
    // Vanora's catalog can change the API for the same model while the session is open.
    let requested_api =
        (provider.id() != crate::runtime::provider::VANORA_PROVIDER_ID).then_some(api);
    let provider_client = provider::ProviderClient::new(
        provider.clone(),
        requested_api,
        model_id,
        auth.api_key.clone(),
        base_url.clone(),
        google_cloud_project.clone(),
        google_cloud_location.clone(),
    )?;
    let model = provider_client.model_record().cloned().unwrap_or(model);
    let model_value = model.to_pi_model_value()?;

    let mut subagent_config = subagent_config.clone();
    subagent_config.provider = provider.clone();
    subagent_config.api = requested_api;
    subagent_config.model = model_id.to_owned();
    subagent_config.api_key = auth.api_key;
    subagent_config.api_key_override =
        runtime_overrides.and_then(|overrides| overrides.api_key.clone());
    subagent_config.base_url = base_url;
    subagent_config.base_url_override =
        runtime_overrides.and_then(|overrides| overrides.base_url.clone());
    subagent_config.google_cloud_project = google_cloud_project;
    subagent_config.google_cloud_location = google_cloud_location;
    subagent_config.request_options = request_options.clone();
    subagent_config.request_options.persistent = false;
    subagent_config.provider_overrides = runtime_provider_overrides.clone();

    Ok(PreparedModelSwitch {
        provider,
        api,
        model,
        model_id: model_id.to_owned(),
        model_value,
        provider_client,
        subagent_config,
        request_options,
        configured_reasoning,
        credential_type,
    })
}

/// Prepare a model switch for a model recorded in session history.
///
/// Unlike an explicit switch, a model that no longer exists may be replaced by
/// the caller's current model for the same provider.
pub(crate) async fn prepare_persisted_model_switch(
    provider_id: &str,
    model_id: &str,
    preferred_model_id: Option<&str>,
    request_options: &ProviderRequestOptions,
    thinking_selection: ThinkingSelection,
    runtime_provider_overrides: &HashMap<String, RuntimeProviderOverrides>,
    subagent_config: &SubagentConfig,
) -> Result<PreparedModelSwitch> {
    let runtime_overrides = runtime_provider_overrides.get(provider_id);
    let explicit_api_key = runtime_overrides.and_then(|overrides| overrides.api_key.clone());
    let base_url_override = runtime_overrides.and_then(|overrides| overrides.base_url.as_deref());
    let model_config = ModelConfig::load_default_shared()?;
    let (provider, model, _, resolution) = configured_model_for_persisted_selection(
        &model_config,
        provider_id,
        model_id,
        preferred_model_id,
        explicit_api_key,
        base_url_override,
        true,
    )
    .await?;
    if let ModelResolution::Fallback {
        requested,
        resolved,
    } = &resolution
    {
        log::warn!(
            "branch model {} is no longer available; switching to {}",
            requested,
            resolved
        );
    }
    prepare_model_switch(
        provider.id(),
        &model.id,
        request_options,
        thinking_selection,
        runtime_provider_overrides,
        subagent_config,
        true,
    )
    .await
}

pub(crate) async fn configured_model_snapshot(
    runtime_provider_overrides: &HashMap<String, RuntimeProviderOverrides>,
) -> Result<Vec<ConfiguredProviderModels>> {
    let model_config = ModelConfig::load_default_shared()?;
    let mut providers =
        configured_chat_models_with_config(None, None, None, None, Some(model_config.as_ref()))
            .await?;

    for (provider_id, overrides) in runtime_provider_overrides {
        if overrides.api_key.is_none() && overrides.base_url.is_none() {
            continue;
        }
        let Some(provider) = model_config.provider_kind(provider_id)? else {
            continue;
        };
        let configured = configured_chat_models_with_config(
            Some(provider),
            None,
            overrides.api_key.clone(),
            overrides.base_url.as_deref(),
            Some(model_config.as_ref()),
        )
        .await?;
        let configured = configured
            .into_iter()
            .find(|configured| configured.provider.id() == provider_id);
        if let Some(configured) = configured {
            if let Some(existing) = providers
                .iter_mut()
                .find(|existing| existing.provider.id() == provider_id)
            {
                *existing = configured;
            } else {
                providers.push(configured);
            }
        } else {
            providers.retain(|existing| existing.provider.id() != provider_id);
        }
    }

    let provider_rank = |provider_id: &str| {
        all_providers()
            .iter()
            .position(|spec| spec.id == provider_id)
            .or_else(|| {
                model_config
                    .provider_ids()
                    .position(|configured_id| configured_id == provider_id)
                    .map(|index| all_providers().len() + index)
            })
            .unwrap_or(usize::MAX)
    };
    providers.sort_by_key(|configured| provider_rank(configured.provider.id()));
    Ok(providers)
}

/// Switch the run's provider to a prepared model and apply the effective
/// thinking selection. A scoped cycle's pinned level overrides the inherited
/// selection; otherwise the current selection is clamped exactly like
/// `set_model`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn apply_model_switch(
    provider: &mut provider::ProviderClient,
    subagent_config: &mut SubagentConfig,
    request_options: &mut ProviderRequestOptions,
    thinking_selection: &mut super::session_model::LiveSelection,
    configured_reasoning: &mut Option<ThinkingLevel>,
    credential_type: &mut Option<String>,
    runtime_provider_overrides: &HashMap<String, RuntimeProviderOverrides>,
    persistence: Option<&Persistence>,
    read_snapshot: &Arc<Mutex<crate::runtime::storage::transcript::SessionSnapshot>>,
    provider_id: &str,
    model_id: &str,
    thinking_override: Option<ThinkingSelection>,
    speed: ModelSpeed,
) -> Result<()> {
    let mut switch = prepare_model_switch(
        provider_id,
        model_id,
        request_options,
        thinking_selection.thinking(),
        runtime_provider_overrides,
        subagent_config,
        true,
    )
    .await?;
    let speed = selected_model_speed(&switch.model, speed)?;
    switch.request_options.model_speed = speed;
    let identity = provider.history_identity();
    let identity_changed = identity.0 != switch.provider.id()
        || identity.1 != switch.api.as_str()
        || identity.2 != switch.model_id;
    if !identity_changed {
        switch.configured_reasoning = *configured_reasoning;
    }
    let inherited = thinking_override.unwrap_or_else(|| {
        if identity_changed {
            thinking_selection.thinking()
        } else {
            thinking_selection.requested()
        }
    });
    let effective_selection = normalized_thinking_selection(inherited, Some(&switch.model));
    let stored = super::session_model::selection_to_store(&switch.provider_client, inherited);
    apply_thinking_selection(
        &mut switch.request_options,
        effective_selection,
        switch.configured_reasoning,
    );
    switch.subagent_config.request_options.reasoning = switch.request_options.reasoning;
    if identity_changed {
        append_session_entry(
            persistence,
            read_snapshot,
            "model_change",
            serde_json::json!({
                "provider": switch.provider.id(),
                "modelId": switch.model_id,
            }),
        )?;
    }
    if stored != thinking_selection.requested()
        && let Some(data) = thinking_selection_entry(stored)
    {
        append_session_entry(persistence, read_snapshot, "thinking_level_change", data)?;
    }
    *provider = switch.provider_client;
    *subagent_config = switch.subagent_config;
    *configured_reasoning = switch.configured_reasoning;
    *request_options = switch.request_options;
    *credential_type = switch.credential_type;
    thinking_selection.select(
        provider,
        credential_type.as_deref(),
        request_options.model_speed,
        stored,
    );
    Ok(())
}

/// Apply controls queued while a run owned the session. This runs at a turn
/// boundary, before the next provider request is built. Model changes are
/// resolved first, then a thinking cycle advances on the active model, then
/// automatic compaction and retry toggles are persisted on the active branch.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn apply_pending_switches(
    provider: &mut provider::ProviderClient,
    subagent_config: &mut SubagentConfig,
    request_options: &mut ProviderRequestOptions,
    thinking_selection: &mut super::session_model::LiveSelection,
    configured_reasoning: &mut Option<ThinkingLevel>,
    credential_type: &mut Option<String>,
    runtime_provider_overrides: &HashMap<String, RuntimeProviderOverrides>,
    persistence: Option<&Persistence>,
    read_snapshot: &Arc<Mutex<crate::runtime::storage::transcript::SessionSnapshot>>,
    scoped_models: &[ScopedModel],
    auto_compaction_enabled: &mut bool,
    auto_retry_enabled: &mut bool,
    pending: &PendingSwitchHandle,
    sink: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> Result<()> {
    let state = pending.take();
    let previous_model = {
        let (provider_id, api, model_id) = provider.history_identity();
        (provider_id.to_owned(), api.to_owned(), model_id.to_owned())
    };
    let previous_thinking_selection = thinking_selection.thinking();
    let previous_speed = request_options.model_speed.unwrap_or_default();
    let refreshed = provider.refresh_vanora_model(
        &subagent_config.provider,
        subagent_config.api,
        &subagent_config.api_key,
        subagent_config.base_url.as_deref(),
    )?;
    if refreshed {
        let requested = thinking_selection.requested();
        thinking_selection.select(
            provider,
            credential_type.as_deref(),
            request_options.model_speed,
            requested,
        );
        apply_thinking_selection(
            request_options,
            normalized_thinking_selection(requested, provider.model_record()),
            *configured_reasoning,
        );
        subagent_config.request_options.reasoning = request_options.reasoning;
    }
    let previous_auto_compaction = *auto_compaction_enabled;
    let previous_auto_retry = *auto_retry_enabled;
    if let Some(request) = state.model {
        apply_model_switch(
            provider,
            subagent_config,
            request_options,
            thinking_selection,
            configured_reasoning,
            credential_type,
            runtime_provider_overrides,
            persistence,
            read_snapshot,
            &request.provider_id,
            &request.model_id,
            None,
            request.speed,
        )
        .await?;
    } else if let Some(direction) = state.model_cycle {
        let providers = configured_model_snapshot(runtime_provider_overrides).await?;
        let (current_provider, _, current_model) = provider.history_identity();
        if let Some((provider_id, model_id, pinned_thinking_level)) = next_cycle_target(
            &providers,
            scoped_models,
            current_provider,
            current_model,
            direction,
        ) {
            apply_model_switch(
                provider,
                subagent_config,
                request_options,
                thinking_selection,
                configured_reasoning,
                credential_type,
                runtime_provider_overrides,
                persistence,
                read_snapshot,
                &provider_id,
                &model_id,
                pinned_thinking_level,
                ModelSpeed::Standard,
            )
            .await?;
        }
    }
    let selection = if let Some(selection) = state.thinking {
        Some(super::session_model::selection_to_store(
            provider, selection,
        ))
    } else if state.cycle_thinking {
        next_thinking_level(provider.model_record(), request_options.reasoning)
            .map(thinking_selection_from_name)
    } else {
        None
    };
    if let Some(selection) = selection
        && thinking_selection.requested() != selection
    {
        if let Some(data) = thinking_selection_entry(selection) {
            append_session_entry(persistence, read_snapshot, "thinking_level_change", data)?;
        }
        thinking_selection.set_thinking(selection);
        apply_thinking_selection(
            request_options,
            normalized_thinking_selection(selection, provider.model_record()),
            *configured_reasoning,
        );
        subagent_config.request_options.reasoning = request_options.reasoning;
    }
    let next_auto_compaction = state.auto_compaction.unwrap_or(*auto_compaction_enabled);
    let next_auto_retry = state.auto_retry.unwrap_or(*auto_retry_enabled);
    if next_auto_compaction != *auto_compaction_enabled || next_auto_retry != *auto_retry_enabled {
        append_session_entry(
            persistence,
            read_snapshot,
            "agent_settings_change",
            agent_settings_value(AgentSettings {
                auto_compaction_enabled: next_auto_compaction,
                auto_retry_enabled: next_auto_retry,
            }),
        )?;
        *auto_compaction_enabled = next_auto_compaction;
        *auto_retry_enabled = next_auto_retry;
    }

    let current_model = {
        let (provider_id, api, model_id) = provider.history_identity();
        if !refreshed
            && previous_model.0 == provider_id
            && previous_model.1 == api
            && previous_model.2 == model_id
            && previous_speed == request_options.model_speed.unwrap_or_default()
        {
            None
        } else {
            Some(model_info_with_speed(
                model_info_value(
                    provider.model_record(),
                    provider_id,
                    model_id,
                    Some(api),
                    credential_type.as_deref(),
                )?,
                request_options.model_speed,
            ))
        }
    };
    if let Some(model) = current_model {
        sink(AgentEvent::SessionModelChanged { model })?;
    }
    if (refreshed || thinking_selection.thinking() != previous_thinking_selection)
        && let Some(level) = thinking_selection_level_name(thinking_selection.thinking())
    {
        sink(AgentEvent::SessionThinkingLevelChanged {
            level: level.to_owned(),
        })?;
    }
    let auto_compaction_enabled =
        (*auto_compaction_enabled != previous_auto_compaction).then_some(*auto_compaction_enabled);
    let auto_retry_enabled =
        (*auto_retry_enabled != previous_auto_retry).then_some(*auto_retry_enabled);
    if auto_compaction_enabled.is_some() || auto_retry_enabled.is_some() {
        sink(AgentEvent::SessionSettingsChanged {
            auto_compaction_enabled,
            auto_retry_enabled,
        })?;
    }
    Ok(())
}

pub(crate) fn thinking_selection_level_name(selection: ThinkingSelection) -> Option<&'static str> {
    match selection {
        ThinkingSelection::Unspecified => None,
        ThinkingSelection::Off => Some("off"),
        ThinkingSelection::Persistent => Some("persistent"),
        ThinkingSelection::Level(level) => Some(thinking_level_name(level)),
    }
}

pub(crate) fn thinking_selection_entry(selection: ThinkingSelection) -> Option<Value> {
    let thinking_level = thinking_selection_level_name(selection)?;
    Some(serde_json::json!({ "thinkingLevel": thinking_level }))
}

pub(crate) fn persisted_thinking_selection(
    snapshot: &crate::runtime::storage::transcript::SessionSnapshot,
) -> Result<ThinkingSelection> {
    let Some(entry) = snapshot
        .active_branch()?
        .into_iter()
        .rev()
        .find(|entry| entry.kind == "thinking_level_change")
    else {
        return Ok(ThinkingSelection::Unspecified);
    };
    let level = entry
        .data
        .get("thinkingLevel")
        .and_then(Value::as_str)
        .with_context(|| format!("thinking-level entry {} has no string level", entry.id))?;
    if level == "persistent" {
        return Ok(ThinkingSelection::Persistent);
    }
    if level == "off" {
        return Ok(ThinkingSelection::Off);
    }
    let thinking_level = match level {
        "minimal" => ThinkingLevel::Minimal,
        "low" => ThinkingLevel::Low,
        "medium" => ThinkingLevel::Medium,
        "high" => ThinkingLevel::High,
        "xhigh" => ThinkingLevel::Xhigh,
        "max" => ThinkingLevel::Max,
        _ => anyhow::bail!(
            "thinking-level entry {} has invalid level {level:?}",
            entry.id
        ),
    };
    Ok(ThinkingSelection::Level(thinking_level))
}

pub(crate) fn thinking_level_name(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Minimal => "minimal",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::Xhigh => "xhigh",
        ThinkingLevel::Max => "max",
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct AgentSettings {
    pub(crate) auto_compaction_enabled: bool,
    pub(crate) auto_retry_enabled: bool,
}

pub(crate) fn agent_settings_value(settings: AgentSettings) -> Value {
    serde_json::json!({
        "autoCompactionEnabled": settings.auto_compaction_enabled,
        "autoRetryEnabled": settings.auto_retry_enabled,
    })
}

pub(crate) fn decode_agent_settings(data: &Value, entry_id: EntryId) -> Result<AgentSettings> {
    let auto_compaction_enabled = data
        .get("autoCompactionEnabled")
        .and_then(Value::as_bool)
        .with_context(|| {
            format!("agent-settings entry {entry_id} has no boolean autoCompactionEnabled")
        })?;
    let auto_retry_enabled = data
        .get("autoRetryEnabled")
        .and_then(Value::as_bool)
        .with_context(|| {
            format!("agent-settings entry {entry_id} has no boolean autoRetryEnabled")
        })?;
    Ok(AgentSettings {
        auto_compaction_enabled,
        auto_retry_enabled,
    })
}

pub(crate) fn persisted_session_settings(
    snapshot: &crate::runtime::storage::transcript::SessionSnapshot,
) -> Result<SessionDefaults> {
    let mut settings = snapshot
        .metadata
        .0
        .get("runtimeDefaults")
        .map(SessionDefaults::deserialize)
        .transpose()
        .context("decode session runtime defaults")?
        .unwrap_or_default();
    if let Some(entry) = snapshot
        .active_branch()?
        .into_iter()
        .rev()
        .find(|entry| entry.kind == "agent_settings_change")
    {
        let changes = decode_agent_settings(&entry.data, entry.id)?;
        settings.auto_compaction_enabled = changes.auto_compaction_enabled;
        settings.auto_retry_enabled = changes.auto_retry_enabled;
    }
    Ok(settings)
}

#[cfg(test)]
mod model_resolution_tests {
    use super::*;
    use crate::runtime::model_catalog::{ModelCapabilities, ModelCost};

    fn model(id: &str) -> ModelRecord {
        ModelRecord {
            provider: "private-fixture".to_owned(),
            id: id.to_owned(),
            name: id.to_owned(),
            api: "openai-completions".to_owned(),
            base_url: None,
            context_window: 1024,
            max_output_tokens: 128,
            capabilities: ModelCapabilities::default(),
            cost: ModelCost::default(),
            thinking_level_map: None,
            prompt_cache: None,
            input_limits: None,
            headers: Default::default(),
            compat: None,
            extra: Default::default(),
        }
    }

    #[test]
    fn persisted_model_resolution_prefers_exact_then_current_then_first() {
        let models = vec![model("new-model"), model("other-model")];

        assert_eq!(
            select_model_for_persisted_reference(&models, "new-model", Some("other-model")),
            Some((models[0].clone(), ModelResolution::Exact))
        );
        assert_eq!(
            select_model_for_persisted_reference(&models, "removed-model", Some("new-model")),
            Some((
                models[0].clone(),
                ModelResolution::Fallback {
                    requested: "removed-model".to_owned(),
                    resolved: "new-model".to_owned(),
                }
            ))
        );
        assert_eq!(
            select_model_for_persisted_reference(&models, "removed-model", Some("missing-model")),
            Some((
                models[0].clone(),
                ModelResolution::Fallback {
                    requested: "removed-model".to_owned(),
                    resolved: "new-model".to_owned(),
                }
            ))
        );
        assert_eq!(
            select_model_for_persisted_reference(&[], "removed-model", None),
            None
        );
    }
}
