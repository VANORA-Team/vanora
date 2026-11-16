//! Initial chat model selection from authenticated provider catalogs.

use anyhow::Result;

use crate::model_catalog::{ModelRecord, chat_models, select_initial_chat_model};

use super::{
    ProviderApi, ProviderKind, ResolvedProviderAuth, all_providers, resolve_provider_auth,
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
    let mut available = Vec::new();
    for spec in all_providers() {
        if spec.chat_apis.is_empty()
            || provider_filter.is_some_and(|provider| provider.id() != spec.id)
            || api_filter.is_some_and(|api| !spec.chat_apis.contains(&api))
        {
            continue;
        }

        let provider = spec.id.parse::<ProviderKind>()?;
        let allow_generic_api_key = provider_filter.is_some();
        let key = if provider_filter.is_some() {
            explicit_api_key.clone()
        } else {
            None
        };
        let auth = resolve_provider_auth(provider, key, base_url, allow_generic_api_key).await?;
        if !auth.configured {
            continue;
        }

        let mut models = chat_models(provider.id());
        if let Some(api) = api_filter {
            models.retain(|model| model.api == api.as_str());
        }
        if models.is_empty() {
            continue;
        }
        available.push(ConfiguredProviderModels {
            provider,
            models,
            auth,
        });
    }
    Ok(available)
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
