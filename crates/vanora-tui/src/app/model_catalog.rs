//! Model catalog refreshes for the model picker and autocomplete.

use super::*;

/// The status `App::apply_model_catalog_refresh` leaves after a failed refresh, which the model
/// picker repeats below its list.
pub(crate) const MODEL_CATALOG_REFRESH_FAILED: &str = "Model catalog refresh failed";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ModelCatalogRefreshRequest {
    pub(crate) request_id: u64,
    pub(crate) provider: String,
}

#[derive(Clone)]
pub(crate) struct ModelCatalogRefreshSink {
    pub(crate) tab_id: usize,
    pub(crate) event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
}

impl ModelCatalogRefreshSink {
    pub(crate) fn report_warning(&self, warning: String) {
        let _ = self
            .event_tx
            .send((self.tab_id, UiEvent::ModelCatalogWarning(warning)));
    }
}

fn autocomplete_value_provider(value: &str) -> Option<&str> {
    value
        .split_once('/')
        .map(|(provider, _)| provider)
        .filter(|provider| !provider.is_empty())
}

fn merge_model_autocomplete_items(
    old_items: Vec<PromptAutocompleteItem>,
    provider: &str,
    refreshed: Vec<PromptAutocompleteItem>,
    current_model: Option<&str>,
) -> Vec<PromptAutocompleteItem> {
    let mut seen = HashSet::new();
    let mut refreshed = refreshed
        .into_iter()
        .filter(|item| autocomplete_value_provider(&item.value) == Some(provider))
        .filter(|item| seen.insert(item.value.clone()))
        .collect::<Vec<_>>();
    if let Some(current_model) = current_model
        && autocomplete_value_provider(current_model) == Some(provider)
        && !refreshed.iter().any(|item| item.value == current_model)
    {
        let mut current_item = old_items
            .iter()
            .find(|item| item.value == current_model)
            .cloned()
            .unwrap_or_else(|| {
                let model = current_model
                    .strip_prefix(&format!("{provider}/"))
                    .unwrap_or(current_model);
                prompt_model_autocomplete_item(provider, model, None)
            });
        current_item.fast_description = None;
        refreshed.push(current_item);
    }
    let insert_at = old_items
        .iter()
        .position(|item| autocomplete_value_provider(&item.value) == Some(provider));
    let mut merged = old_items
        .into_iter()
        .filter(|item| autocomplete_value_provider(&item.value) != Some(provider))
        .collect::<Vec<_>>();
    let insert_at = insert_at.unwrap_or(merged.len()).min(merged.len());
    merged.splice(insert_at..insert_at, refreshed);
    merged
}

async fn refresh_model_catalog_items(
    provider: &str,
    report_warning: impl FnMut(String),
) -> ModelCatalogRefreshResult {
    // Core's default refresh options are network-enabled and non-forcing; the explicit
    // timeout keeps this interactive refresh bounded like the startup refresh.
    let timeout = Duration::from_millis(vanora_core::runtime::MODEL_CATALOG_REFRESH_TIMEOUT_MS);
    vanora_core::runtime::refresh_provider_model_catalog_with_diagnostics(
        provider,
        None,
        None,
        timeout,
        report_warning,
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    cached_model_items(provider)
}

pub(crate) fn cached_model_items(provider: &str) -> ModelCatalogRefreshResult {
    let (config, _) = ModelConfig::load_default_lenient();
    let records = config
        .chat_models(provider)
        .map_err(|error| format!("{error:#}"))?;
    let mut seen = HashSet::new();
    Ok(records
        .into_iter()
        .filter_map(|record| {
            let item = PromptAutocompleteItem::from(&record);
            seen.insert(item.value.clone()).then_some(item)
        })
        .collect())
}

impl App {
    fn model_catalog_refresh_provider(&self) -> Option<String> {
        self.current_model_value
            .as_deref()
            .and_then(autocomplete_value_provider)
            .or_else(|| {
                self.model_autocomplete_items
                    .first()
                    .and_then(|item| autocomplete_value_provider(&item.value))
            })
            .map(str::to_owned)
    }

    pub(crate) fn begin_model_catalog_refresh(&mut self) -> Option<ModelCatalogRefreshRequest> {
        if self.remote_access.is_some() {
            return None;
        }
        let provider = self.model_catalog_refresh_provider()?;
        if let Some(existing) = self.model_catalog_refresh.as_ref()
            && existing.provider == provider
        {
            self.status = "Refreshing model catalogs…".to_owned();
            return None;
        }
        let request = ModelCatalogRefreshRequest {
            request_id: self.next_model_catalog_refresh_id,
            provider,
        };
        self.next_model_catalog_refresh_id =
            self.next_model_catalog_refresh_id.wrapping_add(1).max(1);
        self.model_catalog_refresh = Some(request.clone());
        self.status = "Refreshing model catalogs…".to_owned();
        Some(request)
    }

    pub(crate) fn spawn_model_catalog_refresh(&mut self) {
        let Some(sink) = self.model_catalog_refresh_sink.clone() else {
            return;
        };
        let Some(request) = self.begin_model_catalog_refresh() else {
            return;
        };
        tokio::spawn(async move {
            let result = refresh_model_catalog_items(&request.provider, |warning| {
                sink.report_warning(warning);
            })
            .await;
            let _ = sink.event_tx.send((
                sink.tab_id,
                UiEvent::ModelCatalogRefreshed {
                    request_id: request.request_id,
                    provider: request.provider,
                    result,
                },
            ));
        });
    }

    pub(crate) fn cancel_model_catalog_refresh(&mut self) {
        self.model_catalog_refresh = None;
    }

    pub(crate) fn selected_model_picker_value(&self) -> Option<String> {
        let picker = self.model_picker.as_ref()?;
        picker
            .filtered_item(picker.selected)
            .map(|item| item.value.clone())
    }

    pub(crate) fn apply_model_catalog_refresh(
        &mut self,
        request_id: u64,
        provider: &str,
        result: ModelCatalogRefreshResult,
    ) {
        let matches = self.model_catalog_refresh.as_ref().is_some_and(|request| {
            request.request_id == request_id && request.provider == provider
        });
        if !matches {
            return;
        }
        self.model_catalog_refresh = None;
        if self.model_picker.is_none()
            || self.model_catalog_refresh_provider().as_deref() != Some(provider)
        {
            return;
        }
        match result {
            Ok(items) => {
                // The refresh lands while the picker may be open: keep the row the user is on by
                // its value, and keep the index (clamped) when the catalog dropped that model.
                let selected = self.selected_model_picker_value();
                let old_index = self
                    .model_picker
                    .as_ref()
                    .map_or(0, |picker| picker.selected);
                let old_items = std::mem::take(&mut self.model_autocomplete_items);
                self.model_autocomplete_items = merge_model_autocomplete_items(
                    old_items,
                    provider,
                    items,
                    self.current_model_value.as_deref(),
                );
                let picker_items = self.model_autocomplete_items.clone();
                if let Some(picker) = self.model_picker.as_mut() {
                    picker.items = picker_items;
                    picker.refilter(
                        self.model_picker_scope,
                        &self.scoped_models,
                        self.current_model_value.as_deref(),
                        self.default_model_value.as_deref(),
                    );
                    picker.selected = selected
                        .as_deref()
                        .and_then(|value| picker.filtered_position(value))
                        .unwrap_or_else(|| old_index.min(picker.filtered.len().saturating_sub(1)));
                }
                self.status = "Model catalog refreshed".to_owned();
            }
            Err(error) => {
                self.status = format!(
                    "{MODEL_CATALOG_REFRESH_FAILED}: {}",
                    sanitize_terminal_text(&error)
                );
            }
        }
    }
}
