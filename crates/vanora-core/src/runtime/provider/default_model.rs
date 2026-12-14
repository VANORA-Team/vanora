//! Initial chat model selection from authenticated provider catalogs.

use anyhow::Result;
use futures_util::future::join_all;

use crate::runtime::ModelConfig;
use crate::runtime::model_catalog::{ModelRecord, chat_models, select_initial_chat_model};

use super::{
    ProviderApi, ProviderKind, ResolvedProviderAuth, all_providers,
    credentials::{StoredAuthSnapshot, check_provider_auth_with_snapshot},
    resolve_provider_auth,
};

/// One provider's models that are available with the currently configured auth.
pub struct ConfiguredProviderModels {
    pub provider: ProviderKind,
    pub models: Vec<ModelRecord>,
    pub auth: ResolvedProviderAuth,
}

/// Build an ordered snapshot of models available to the current process.
///
/// Provider order follows Pi's native provider registry, and each provider's
/// model order follows its current static-plus-dynamic catalog. `provider_filter`
/// narrows discovery when `--provider` or `VANORA_PROVIDER` was supplied.
pub async fn configured_chat_models(
    provider_filter: Option<ProviderKind>,
    api_filter: Option<ProviderApi>,
    explicit_api_key: Option<String>,
    base_url: Option<&str>,
) -> Result<Vec<ConfiguredProviderModels>> {
    configured_chat_models_with_config(
        provider_filter,
        api_filter,
        explicit_api_key,
        base_url,
        None,
    )
    .await
}

/// Discover authenticated built-in and `models.json` chat models in Pi order.
pub async fn configured_chat_models_with_config(
    provider_filter: Option<ProviderKind>,
    api_filter: Option<ProviderApi>,
    explicit_api_key: Option<String>,
    base_url: Option<&str>,
    model_config: Option<&ModelConfig>,
) -> Result<Vec<ConfiguredProviderModels>> {
    configured_chat_models_with_diagnostics(
        provider_filter,
        api_filter,
        explicit_api_key,
        base_url,
        model_config,
        |warning| log::warn!("vanora: {warning}"),
    )
    .await
}

/// Discover chat models and route recoverable lookup warnings through the caller.
pub async fn configured_chat_models_with_diagnostics(
    provider_filter: Option<ProviderKind>,
    api_filter: Option<ProviderApi>,
    explicit_api_key: Option<String>,
    base_url: Option<&str>,
    model_config: Option<&ModelConfig>,
    report_warning: impl FnMut(String),
) -> Result<Vec<ConfiguredProviderModels>> {
    let allow_generic_api_key = provider_filter.is_some();
    configured_chat_models_with_auth_policy(
        provider_filter,
        api_filter,
        explicit_api_key,
        base_url,
        model_config,
        allow_generic_api_key,
        report_warning,
    )
    .await
}

pub(crate) async fn configured_chat_models_with_auth_policy(
    provider_filter: Option<ProviderKind>,
    api_filter: Option<ProviderApi>,
    explicit_api_key: Option<String>,
    base_url: Option<&str>,
    model_config: Option<&ModelConfig>,
    allow_generic_api_key: bool,
    mut report_warning: impl FnMut(String),
) -> Result<Vec<ConfiguredProviderModels>> {
    let mut available = Vec::new();
    let mut providers = Vec::new();
    let has_provider_filter = provider_filter.is_some();
    if let Some(provider) = provider_filter.clone() {
        providers.push(provider);
    } else {
        for spec in all_providers() {
            if let Some(provider) = model_config
                .map(|config| config.provider_kind(spec.id))
                .transpose()?
                .flatten()
            {
                providers.push(provider);
            } else {
                providers.push(spec.id.parse::<ProviderKind>()?);
            }
        }
        if let Some(config) = model_config {
            for id in config.provider_ids() {
                if crate::runtime::provider::provider_spec(id).is_none()
                    && let Some(provider) = config.provider_kind(id)?
                {
                    providers.push(provider);
                }
            }
        }
    }
    let candidate_providers = providers
        .into_iter()
        .filter(|provider| {
            let provider_apis = provider.chat_apis();
            !provider_apis.is_empty()
                && !api_filter.is_some_and(|api| !provider_apis.contains(&api))
        })
        .collect::<Vec<_>>();
    let snapshot = StoredAuthSnapshot::load()?;
    // Check all providers concurrently against the single credential snapshot
    // without triggering network OAuth refreshes or remote catalog fetches.
    let checked = join_all(candidate_providers.into_iter().map(|provider| {
        let key = if has_provider_filter {
            explicit_api_key.clone()
        } else {
            None
        };
        let snapshot = &snapshot;
        async move {
            let auth = check_provider_auth_with_snapshot(
                provider.clone(),
                key,
                base_url,
                allow_generic_api_key,
                snapshot,
            )
            .await;
            (provider, auth)
        }
    }))
    .await;

    let mut cold_vanora: Option<(usize, ProviderKind)> = None;
    for (provider, auth) in checked {
        let auth = match auth {
            Ok(auth) => auth,
            Err(error) if provider.id() == super::vanora_api::ID && !has_provider_filter => {
                report_warning(format!("cannot resolve Vanora API credentials: {error:#}"));
                continue;
            }
            Err(error) => return Err(error),
        };
        if provider.id() == super::llama_cpp::ID
            && auth.configured
            && provider.configured_runtime().is_none()
            && !chat_models(provider.id())
                .iter()
                .any(|model| model.base_url == auth.base_url)
        {
            // Cold starts have no bundled local models. Only contact a router
            // whose URL the user has explicitly configured.
            let result =
                crate::runtime::model_config::refresh_llama_catalog(&auth, &mut report_warning)
                    .await;
            if let Err(error) = result {
                if has_provider_filter {
                    return Err(error.into());
                }
                report_warning(format!("cannot discover llama.cpp models: {error:#}"));
                continue;
            }
        }
        let models = configured_chat_models_for_provider(&provider, &auth, api_filter);
        if models.is_empty() {
            if provider.id() == super::vanora_api::ID
                && auth.configured
                && super::vanora_api::catalog_for_credential(&auth.api_key).is_none()
            {
                cold_vanora = Some((available.len(), provider));
            }
            continue;
        }
        available.push(ConfiguredProviderModels {
            provider,
            models,
            auth,
        });
    }

    // Only hit the Vanora gateway synchronously on a cold cache when Vanora was
    // explicitly requested or no other configured provider is available.
    if let Some((insert_at, provider)) = cold_vanora
        && (has_provider_filter || available.is_empty())
    {
        let key = if has_provider_filter {
            explicit_api_key.clone()
        } else {
            None
        };
        match resolve_provider_auth(provider.clone(), key, base_url, allow_generic_api_key).await {
            Ok(auth) => {
                let models = configured_chat_models_for_provider(&provider, &auth, api_filter);
                if !models.is_empty() {
                    available.insert(
                        insert_at.min(available.len()),
                        ConfiguredProviderModels {
                            provider,
                            models,
                            auth,
                        },
                    );
                }
            }
            Err(error) if !has_provider_filter => {
                report_warning(format!("cannot resolve Vanora API credentials: {error:#}"));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(available)
}

/// Read a provider's configured chat models after its credentials have been resolved.
pub fn configured_chat_models_for_provider(
    provider: &ProviderKind,
    auth: &ResolvedProviderAuth,
    api_filter: Option<ProviderApi>,
) -> Vec<ModelRecord> {
    if !auth.configured {
        return Vec::new();
    }

    let mut models = if provider.id() == super::vanora_api::ID {
        let Some(models) = super::vanora_api::catalog_for_credential(&auth.api_key) else {
            return Vec::new();
        };
        models.to_vec()
    } else {
        provider
            .configured_runtime()
            .map(|runtime| runtime.models.clone())
            .unwrap_or_else(|| chat_models(provider.id()))
    };
    if provider.id() == "openai-codex" {
        super::codex_tiers::apply(&mut models, Some(&auth.api_key), auth.base_url.as_deref());
    }
    if provider.id() == "openai" && auth.base_url.is_some() {
        for model in &mut models {
            model.restrict_persistent(api_filter, auth.base_url.as_deref());
        }
    }
    if provider.id() == super::llama_cpp::ID && provider.configured_runtime().is_none() {
        models.retain(|model| model.base_url == auth.base_url);
        models.sort_by_key(ModelRecord::rank);
    }
    if let Some(api) = api_filter {
        models.retain(|model| model.api == api.as_str());
    }
    // Pi's github-copilot `filterModels` keeps only the models the OAuth plan
    // reports as available; every other credential sees the full catalog
    // (providers/github-copilot.ts:34-42).
    if provider.id() == "github-copilot"
        && auth.credential_type.as_deref() == Some("oauth")
        && let Some(available) = auth.available_model_ids.as_ref()
    {
        models.retain(|model| available.iter().any(|id| id == &model.id));
    }
    models
}

/// Select Pi coding-agent's initial chat model from authenticated catalogs.
/// Known provider defaults are checked in the pinned resolver's declaration
/// order. The first model in the already ordered available snapshot is the
/// final fallback.
pub fn select_configured_chat_model(
    providers: &[ConfiguredProviderModels],
) -> Option<(&ConfiguredProviderModels, &ModelRecord)> {
    let model = select_initial_chat_model(providers.iter().flat_map(|provider| &provider.models))?;
    let provider = providers
        .iter()
        .find(|provider| provider.provider.id() == model.provider)?;
    Some((provider, model))
}
