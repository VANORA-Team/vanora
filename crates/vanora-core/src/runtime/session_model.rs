//! Model and thinking selection for an `AgentSession`, including switches
//! queued while a run owns the session.

use super::*;

/// Thinking selection carried across CLI, TUI, and persisted sessions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThinkingSelection {
    /// Use the provider/model configuration's current default.
    Unspecified,
    /// Explicitly disable reasoning.
    Off,
    /// Use a concrete reasoning level.
    Level(ThinkingLevel),
    /// Allow the model to manage its time across attempts within one user turn.
    Persistent,
}

/// The active selection is shared with readers while the agent owns a turn. A transcript
/// alone cannot describe an inherited default or an account-specific model.
#[derive(Clone)]
pub(crate) struct LiveSelection(Arc<Mutex<SelectedModel>>);

struct SelectedModel {
    provider: String,
    api: String,
    id: String,
    record: Option<Arc<ModelRecord>>,
    vanora_account: Option<[u8; 32]>,
    credential_type: Option<String>,
    speed: Option<ModelSpeed>,
    requested: ThinkingSelection,
    // A saved off may have been written before the gateway reported any reasoning levels.
    // Only use the resume default if the refreshed model actually rules out off.
    resume_default: Option<ThinkingSelection>,
}

impl SelectedModel {
    fn new(
        client: &provider::ProviderClient,
        credential_type: Option<&str>,
        speed: Option<ModelSpeed>,
        thinking: ThinkingSelection,
    ) -> Self {
        let (provider, api, id) = client.history_identity();
        Self {
            provider: provider.into(),
            api: api.into(),
            id: id.into(),
            record: client.shared_model_record(),
            vanora_account: client.vanora_account,
            credential_type: credential_type.map(str::to_owned),
            speed,
            requested: thinking,
            resume_default: None,
        }
    }

    fn choice(&self, model: Option<&ModelRecord>) -> ThinkingSelection {
        if let Some(default) = self.resume_default
            && normalized_thinking_selection(self.requested, model) != ThinkingSelection::Off
        {
            return default;
        }
        self.requested
    }

    fn current_record(&self) -> Option<Arc<ModelRecord>> {
        self.vanora_account
            .and_then(|account| provider::vanora_account_model(account, &self.id))
            .map(Arc::new)
            .or_else(|| self.record.clone())
    }
}

impl LiveSelection {
    pub(crate) fn new(
        client: &provider::ProviderClient,
        credential_type: Option<&str>,
        speed: Option<ModelSpeed>,
        thinking: ThinkingSelection,
    ) -> Self {
        Self(Arc::new(Mutex::new(SelectedModel::new(
            client,
            credential_type,
            speed,
            thinking,
        ))))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SelectedModel> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn requested(&self) -> ThinkingSelection {
        let selected = self.lock();
        if selected.resume_default.is_some() {
            return selected.choice(selected.current_record().as_deref());
        }
        selected.requested
    }

    pub(crate) fn restore_off(&self, default: ThinkingSelection) {
        self.lock().resume_default = Some(default);
    }

    pub(crate) fn thinking(&self) -> ThinkingSelection {
        let selected = self.lock();
        let record = selected.current_record();
        normalized_thinking_selection(selected.choice(record.as_deref()), record.as_deref())
    }

    fn levels(&self) -> Vec<String> {
        self.lock()
            .current_record()
            .as_deref()
            .map(supported_thinking_levels)
            .unwrap_or_else(|| vec!["off"])
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    pub(crate) fn set_thinking(&self, value: ThinkingSelection) {
        let mut selected = self.lock();
        selected.requested = value;
        selected.resume_default = None;
    }

    pub(crate) fn select(
        &self,
        client: &provider::ProviderClient,
        credential_type: Option<&str>,
        speed: Option<ModelSpeed>,
        thinking: ThinkingSelection,
    ) {
        *self.lock() = SelectedModel::new(client, credential_type, speed, thinking);
    }

    pub(crate) fn read(&self) -> Result<(Value, ThinkingSelection)> {
        let selected = self.lock();
        let record = selected.current_record();
        let model = model_info_value(
            record.as_deref(),
            &selected.provider,
            &selected.id,
            Some(&selected.api),
            selected.credential_type.as_deref(),
        )?;
        Ok((
            model_info_with_speed(model, selected.speed),
            normalized_thinking_selection(selected.choice(record.as_deref()), record.as_deref()),
        ))
    }
}

/// Gateway capabilities are refreshed in the background. Keep the requested level
/// across those updates, while static models retain their effective branch level.
pub(crate) fn selection_to_store(
    client: &provider::ProviderClient,
    requested: ThinkingSelection,
) -> ThinkingSelection {
    if client.vanora_account.is_some() && requested != ThinkingSelection::Persistent {
        requested
    } else {
        normalized_thinking_selection(requested, client.model_record())
    }
}

/// Direction used when cycling through the ordered authenticated model list.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ModelCycleDirection {
    #[default]
    Forward,
    Backward,
}

/// Serving speed explicitly selected for the current model.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ModelSpeed {
    #[default]
    Standard,
    Fast,
}

impl ModelSpeed {
    pub fn from_fast(fast: bool) -> Self {
        if fast { Self::Fast } else { Self::Standard }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Fast => "fast",
        }
    }
}

/// The public OpenAI API has no tier metadata in its model list. Keep its
/// existing [Priority pricing](https://developers.openai.com/api/docs/pricing.md) list separate.
fn openai_fast_description(model_id: &str) -> Option<&'static str> {
    match model_id {
        "gpt-6-astra" | "gpt-6.1-sol" | "gpt-6.2-astra" | "gpt-6.2-sol" | "gpt-6-luna"
        | "gpt-6-sol" | "gpt-6.1-terra" | "gpt-5.5" | "gpt-5.6-luna" | "gpt-5.6-sol"
        | "gpt-5.6-terra" => Some("Priority tier, higher API cost"),
        _ => None,
    }
}

/// Resolve a speed choice by identity for callers without a model snapshot.
pub fn codex_model_fast_description(provider_id: &str, model_id: &str) -> Option<String> {
    match provider_id {
        "openai" | "vanora" | "openai-codex" => model_record_for_identity(provider_id, model_id)
            .ok()??
            .fast_description()
            .map(str::to_owned),
        _ => None,
    }
}

/// Whether the provider offers a Fast choice for the model.
pub fn codex_model_supports_fast(provider_id: &str, model_id: &str) -> bool {
    codex_model_fast_description(provider_id, model_id).is_some()
}

impl ModelRecord {
    /// The hosted Responses API and the Codex client implement different clocks.
    /// Ordinary reasoning support by itself never enables either one.
    pub fn supports_persistent(&self) -> bool {
        self.supports_persistent_at(self.base_url.as_deref())
    }

    /// A CLI override can route a bundled model to a different endpoint. Keep
    /// the override out of the model metadata exposed to sessions and plugins.
    pub(crate) fn restrict_persistent(&mut self, api: Option<ProviderApi>, base_url: Option<&str>) {
        if self.supports_persistent()
            && (api.is_some_and(|api| api.as_str() != self.api)
                || !self.supports_persistent_at(base_url.or(self.base_url.as_deref())))
        {
            self.thinking_level_map
                .get_or_insert_default()
                .insert("persistent".into(), None);
        }
    }

    fn supports_persistent_at(&self, base_url: Option<&str>) -> bool {
        if !self.capabilities.reasoning || self.capabilities.tools == Some(false) {
            return false;
        }
        let declared = self
            .thinking_level_map
            .as_ref()
            .and_then(|levels| levels.get("persistent"));
        if matches!(declared, Some(None)) {
            return false;
        }
        match self.api.as_str() {
            "openai-codex-responses" => {
                self.provider == "openai-codex"
                    && provider::codex_tiers::persistent_budget(self).is_some()
            }
            "openai-responses" => {
                match declared {
                    Some(mapping) => mapping.as_deref() == Some("persistent"),
                    None => {
                        // Catalog metadata decides for renamed and custom
                        // models; the documented Astra family only covers the
                        // official model list, which omits reasoning levels.
                        let on_official_endpoint = base_url.is_none_or(|url| {
                            url.trim_end_matches('/') == "https://api.openai.com/v1"
                        });
                        if let Some(supported) = self
                            .compat
                            .as_ref()
                            .and_then(|compat| compat.get("supportsPersistent"))
                            .and_then(Value::as_bool)
                        {
                            return supported && self.provider == "openai" && on_official_endpoint;
                        }
                        self.provider == "openai"
                            && on_official_endpoint
                            && (self.id == "gpt-6.3-astra"
                                || self
                                    .id
                                    .strip_prefix("gpt-6.3-astra-")
                                    .is_some_and(|suffix| {
                                        suffix.len() == 10
                                        && time::Date::parse(
                                            suffix,
                                            &time::format_description::well_known::Iso8601::DATE,
                                        )
                                        .is_ok()
                                    }))
                    }
                }
            }
            _ => false,
        }
    }

    /// The Fast choice advertised for this model on its configured API.
    pub fn fast_description(&self) -> Option<&str> {
        match (self.provider.as_str(), self.api.as_str()) {
            ("openai", "openai-responses") => {
                // Catalog metadata decides for renamed and custom models; the
                // priority list only covers bundled records without metadata.
                match self.extra.get("fastDescription").and_then(Value::as_str) {
                    Some(description) => Some(description),
                    None => openai_fast_description(&self.id),
                }
            }
            ("vanora", "openai-responses")
                if self.extra.get("supportsFast").and_then(Value::as_bool) == Some(true) =>
            {
                Some("Faster responses, increased usage")
            }
            ("openai-codex", "openai-codex-responses") => {
                self.extra.get("fastDescription").and_then(Value::as_str)
            }
            _ => None,
        }
    }

    /// Whether this model accepts the Fast serving tier on its configured API.
    pub fn supports_fast(&self) -> bool {
        self.fast_description().is_some()
    }
}

pub(crate) fn selected_model_speed(
    model: &ModelRecord,
    speed: ModelSpeed,
) -> Result<Option<ModelSpeed>> {
    if model.supports_fast() {
        Ok(Some(speed))
    } else if speed == ModelSpeed::Fast {
        bail!(
            "Fast speed is unavailable for {}/{}",
            model.provider,
            model.id
        );
    } else {
        Ok(None)
    }
}

pub(crate) fn model_info_with_speed(mut model: Value, speed: Option<ModelSpeed>) -> Value {
    model["modelSpeed"] = Value::String(speed.unwrap_or_default().as_str().to_owned());
    model
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PendingModelSwitch {
    pub(crate) provider_id: String,
    pub(crate) model_id: String,
    pub(crate) speed: ModelSpeed,
    supports_persistent: bool,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct PendingSwitchState {
    pub(crate) model: Option<PendingModelSwitch>,
    pub(crate) model_cycle: Option<ModelCycleDirection>,
    pub(crate) thinking: Option<ThinkingSelection>,
    pub(crate) cycle_thinking: bool,
    pub(crate) auto_compaction: Option<bool>,
    pub(crate) auto_retry: Option<bool>,
}

/// Session-local overrides for resolving models while a turn owns the agent.
#[derive(Clone, Default)]
pub struct SessionModelCatalog {
    overrides: Arc<HashMap<String, RuntimeProviderOverrides>>,
    pub(crate) selection: Option<LiveSelection>,
}

impl SessionModelCatalog {
    pub(crate) fn thinking_levels(&self) -> Vec<String> {
        self.selection
            .as_ref()
            .map(LiveSelection::levels)
            .unwrap_or_default()
    }

    /// List the Pi-shaped chat models available to this session's credential
    /// snapshot, in provider registry order.
    pub async fn available_models(&self) -> Result<Vec<Value>> {
        configured_model_snapshot(&self.overrides)
            .await?
            .into_iter()
            .flat_map(|provider| provider.models)
            .map(|model| {
                let mut value = model.to_pi_model_value()?;
                value["supportsFast"] = Value::Bool(model.supports_fast());
                if let Some(description) = model.fast_description() {
                    value["fastDescription"] = Value::String(description.to_owned());
                }
                Ok(value)
            })
            .collect()
    }
}

impl fmt::Debug for SessionModelCatalog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionModelCatalog")
            .finish_non_exhaustive()
    }
}

/// Cloneable slot used by RPC frontends to request a model or thinking switch
/// while the session is owned by an in-flight agent run. The agent applies the
/// stored request at the next turn boundary, before its next provider request.
#[derive(Clone, Debug, Default)]
pub struct PendingSwitchHandle {
    pub(crate) state: Arc<Mutex<PendingSwitchState>>,
    pub(crate) catalog: SessionModelCatalog,
}

impl PendingSwitchHandle {
    pub(crate) fn new(
        overrides: &HashMap<String, RuntimeProviderOverrides>,
        selection: LiveSelection,
    ) -> Self {
        Self {
            catalog: SessionModelCatalog {
                overrides: Arc::new(overrides.clone()),
                selection: Some(selection),
            },
            ..Default::default()
        }
    }

    /// Use the same credential and model checks as an idle switch. The request itself
    /// is prepared again at the turn boundary, when authentication may have changed.
    pub async fn request_configured_model(
        &self,
        provider_id: &str,
        model_id: &str,
        speed: ModelSpeed,
    ) -> Result<Value> {
        let config = ModelConfig::load_default_shared()?;
        let overrides = self.catalog.overrides.get(provider_id);
        let (_, model, _) = configured_model_for_selection(
            &config,
            provider_id,
            model_id,
            overrides.and_then(|o| o.api_key.clone()),
            overrides.and_then(|o| o.base_url.as_deref()),
            true,
        )
        .await?;
        self.queue_model(&model, speed)
    }

    /// Validate that the model exists in the configured catalog and remember it
    /// for the next turn. Credential resolution is deferred until the switch is
    /// applied, so auth failures surface on the next provider request.
    pub fn request_model(&self, provider_id: &str, model_id: &str) -> Result<Value> {
        self.request_model_with_speed(provider_id, model_id, ModelSpeed::Standard)
    }

    pub fn request_model_with_speed(
        &self,
        provider_id: &str,
        model_id: &str,
        speed: ModelSpeed,
    ) -> Result<Value> {
        let model = if provider_id == provider::VANORA_PROVIDER_ID {
            self.catalog
                .selection
                .as_ref()
                .and_then(|selection| selection.lock().vanora_account)
                .and_then(|account| provider::vanora_account_model(account, model_id))
                .or_else(|| {
                    self.catalog
                        .overrides
                        .get(provider_id)
                        .and_then(|o| o.api_key.as_deref())
                        .and_then(|key| provider::vanora_model_record(key, model_id))
                })
        } else {
            model_record_for_identity(provider_id, model_id)?
        }
        .with_context(|| format!("Model not found: {provider_id}/{model_id}"))?;
        self.queue_model(&model, speed)
    }

    fn queue_model(&self, model: &ModelRecord, speed: ModelSpeed) -> Result<Value> {
        let value = model_info_with_speed(
            model.to_pi_model_value()?,
            selected_model_speed(model, speed)?,
        );
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.model = Some(PendingModelSwitch {
            provider_id: model.provider.clone(),
            model_id: model.id.clone(),
            speed,
            supports_persistent: model.supports_persistent(),
        });
        state.model_cycle = None;
        Ok(value)
    }

    /// Remember a model-cycle request for the next turn. The configured model
    /// snapshot is resolved when the switch is applied, so the cycled model
    /// reflects the session's current scope and wrapping order.
    pub fn request_model_cycle(&self, direction: ModelCycleDirection) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.model = None;
        state.model_cycle = Some(direction);
    }

    /// Validate against the queued model when both changes target the same turn.
    pub fn request_thinking(&self, selection: ThinkingSelection) -> Result<()> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if selection == ThinkingSelection::Persistent
            && !state.model.as_ref().map_or_else(
                || {
                    self.catalog
                        .thinking_levels()
                        .iter()
                        .any(|level| level == "persistent")
                },
                |model| model.supports_persistent,
            )
        {
            bail!("Persistent reasoning is unavailable for the selected model");
        }
        state.thinking = Some(selection);
        state.cycle_thinking = false;
        Ok(())
    }

    /// Remember a thinking-cycle request for the next turn. The next level is
    /// resolved against the model active when the request is applied.
    pub fn request_thinking_cycle(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.thinking = None;
        state.cycle_thinking = true;
    }

    /// Remember an automatic-compaction toggle for the next turn.
    pub fn request_auto_compaction(&self, enabled: bool) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .auto_compaction = Some(enabled);
    }

    /// Remember an automatic-retry toggle for the next turn.
    pub fn request_auto_retry(&self, enabled: bool) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .auto_retry = Some(enabled);
    }

    pub(crate) fn has_pending(&self) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.model.is_some()
            || state.model_cycle.is_some()
            || state.thinking.is_some()
            || state.cycle_thinking
            || state.auto_compaction.is_some()
            || state.auto_retry.is_some()
    }

    pub(crate) fn take(&self) -> PendingSwitchState {
        std::mem::take(
            &mut *self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    pub(crate) fn clear_model(&self) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .model = None;
    }

    pub(crate) fn clear_thinking(&self) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .thinking = None;
    }
}

impl AgentSession {
    pub(crate) async fn configured_model_snapshot(&self) -> Result<Vec<ConfiguredProviderModels>> {
        configured_model_snapshot(&self.runtime_provider_overrides).await
    }

    /// Handle for querying the session's configured models while a turn is running.
    pub fn model_catalog(&self) -> SessionModelCatalog {
        self.pending_switch.catalog.clone()
    }

    /// List the currently available models in provider registry order.
    pub async fn available_models(&self) -> Result<Vec<Value>> {
        self.model_catalog().available_models().await
    }

    /// Cycle to the next authenticated model in Pi provider/model order.
    /// Returns the RPC payload, or `None` when there is no next model.
    pub async fn cycle_model(&mut self) -> Result<Option<Value>> {
        self.cycle_model_with_direction(ModelCycleDirection::Forward)
            .await
    }

    /// Cycle the active model forward or backward through the configured
    /// scoped list, or through every authenticated model when no scope is set.
    /// A scoped entry's pinned thinking level overrides the inherited level;
    /// otherwise the level is inherited and clamped to the selected model's
    /// supported levels. Both directions wrap.
    pub async fn cycle_model_with_direction(
        &mut self,
        direction: ModelCycleDirection,
    ) -> Result<Option<Value>> {
        if self.queue.snapshot().running {
            anyhow::bail!("cannot cycle model while the session is running");
        }
        let providers = self.configured_model_snapshot().await?;
        let (current_provider, _, current_model) = self.provider.history_identity();
        let is_scoped = !self.scoped_models.is_empty();
        let Some((provider_id, model_id, pinned_thinking_level)) = next_cycle_target(
            &providers,
            &self.scoped_models,
            current_provider,
            current_model,
            direction,
        ) else {
            return Ok(None);
        };
        let inherited_level = match self.thinking_selection() {
            ThinkingSelection::Off => "off",
            ThinkingSelection::Persistent => "persistent",
            ThinkingSelection::Level(level) => thinking_level_name(level),
            ThinkingSelection::Unspecified => self
                .configured_reasoning
                .or(self.request_options.reasoning)
                .map(thinking_level_name)
                .unwrap_or("medium"),
        };
        let requested_level = match pinned_thinking_level {
            Some(ThinkingSelection::Off) => "off".to_owned(),
            Some(ThinkingSelection::Persistent) => "persistent".to_owned(),
            Some(ThinkingSelection::Level(level)) => thinking_level_name(level).to_owned(),
            Some(ThinkingSelection::Unspecified) | None => inherited_level.to_owned(),
        };
        let model = self.set_model(&provider_id, &model_id).await?;

        let levels = self.available_thinking_levels()?;
        let available: Vec<_> = levels.iter().map(String::as_str).collect();
        let thinking_level = clamp_thinking_level(&requested_level, &available);
        self.set_thinking_selection(thinking_selection_from_name(thinking_level))?;
        let thinking_level =
            model_selection::thinking_selection_level_name(self.thinking_selection())
                .unwrap_or("off");
        Ok(Some(serde_json::json!({
            "model": model,
            "thinkingLevel": thinking_level,
            "isScoped": is_scoped,
        })))
    }

    /// Return supported Pi thinking levels for the active model.
    pub fn available_thinking_levels(&self) -> Result<Vec<String>> {
        Ok(self.thinking_selection.levels())
    }

    /// Refresh the adapter and request options together. An older catalog may have
    /// clamped the requested level to off while the account was loading.
    pub(crate) fn refresh_request_model(&mut self) -> Result<bool> {
        if !self.provider.refresh_vanora_model(
            &self.subagent_config.provider,
            self.subagent_config.api,
            &self.subagent_config.api_key,
            self.subagent_config.base_url.as_deref(),
        )? {
            return Ok(false);
        }
        let requested = self.thinking_selection.requested();
        self.thinking_selection.select(
            &self.provider,
            self.credential_type.as_deref(),
            self.request_options.model_speed,
            requested,
        );
        self.apply_thinking_selection(requested);
        self.invalidate_context_usage();
        Ok(true)
    }

    /// Advance the active model's thinking level in Pi's supported-level order.
    /// Returns `None` when the model does not advertise reasoning support.
    pub fn cycle_thinking_level(&mut self) -> Result<Option<String>> {
        self.refresh_request_model()?;
        let Some(next_level) =
            next_thinking_level(self.provider.model_record(), self.request_options.reasoning)
        else {
            return Ok(None);
        };
        self.set_thinking_selection(thinking_selection_from_name(next_level))?;
        Ok(Some(next_level.to_owned()))
    }

    /// Switch subsequent requests to a configured chat model.
    ///
    /// When idle, the credential is resolved from the current Vanora/Pi
    /// provider auth sources each time. Only provider/model identity is written
    /// to the active session branch, and persistence succeeds before the runtime
    /// swaps its current provider client. While a run is active the validated
    /// request is queued for the next turn boundary instead of being persisted
    /// immediately.
    pub async fn set_model(&mut self, provider_id: &str, model_id: &str) -> Result<Value> {
        self.set_model_with_speed(provider_id, model_id, ModelSpeed::Standard)
            .await
    }

    pub async fn set_model_with_speed(
        &mut self,
        provider_id: &str,
        model_id: &str,
        speed: ModelSpeed,
    ) -> Result<Value> {
        let queue = self.queue.snapshot();
        if queue.running {
            return self
                .pending_switch
                .request_configured_model(provider_id, model_id, speed)
                .await;
        }
        if !queue.steering.is_empty() || !queue.follow_up.is_empty() {
            anyhow::bail!("cannot set model while the session is running");
        }

        self.pending_switch.clear_model();
        let mut switch = prepare_model_switch(
            provider_id,
            model_id,
            &self.request_options,
            self.thinking_selection(),
            &self.runtime_provider_overrides,
            &self.subagent_config,
            true,
        )
        .await?;
        let speed = selected_model_speed(&switch.model, speed)?;
        switch.request_options.model_speed = speed;
        let identity = self.provider.history_identity();
        let identity_changed = identity.0 != switch.provider.id()
            || identity.1 != switch.api.as_str()
            || identity.2 != switch.model_id;
        if !identity_changed {
            switch.configured_reasoning = self.configured_reasoning;
        }
        let inherited = if identity_changed {
            self.thinking_selection()
        } else {
            self.thinking_selection.requested()
        };
        let effective_selection = normalized_thinking_selection(inherited, Some(&switch.model));
        let stored = session_model::selection_to_store(&switch.provider_client, inherited);
        apply_thinking_selection(
            &mut switch.request_options,
            effective_selection,
            switch.configured_reasoning,
        );
        switch.subagent_config.request_options.reasoning = switch.request_options.reasoning;
        if identity_changed {
            append_session_entry(
                self.persistence.as_ref(),
                &self.read_snapshot,
                "model_change",
                serde_json::json!({ "provider": switch.provider.id(), "modelId": switch.model_id }),
            )?;
        }
        if stored != self.thinking_selection.requested()
            && let Some(data) = thinking_selection_entry(stored)
        {
            append_session_entry(
                self.persistence.as_ref(),
                &self.read_snapshot,
                "thinking_level_change",
                data,
            )?;
        }
        if !identity_changed && effective_selection != self.thinking_selection() {
            self.pending_switch.clear_thinking();
        }

        // Signing in can change the credential without changing the selected model.
        self.provider = switch.provider_client;
        self.subagent_config = switch.subagent_config;
        self.configured_reasoning = switch.configured_reasoning;
        self.request_options = switch.request_options;
        self.thinking_selection.select(
            &self.provider,
            switch.credential_type.as_deref(),
            speed,
            stored,
        );
        self.credential_type = switch.credential_type;
        Ok(model_info_with_speed(switch.model_value, speed))
    }

    /// Return the Pi-shaped description of the model selected for this
    /// session's subsequent requests.
    pub fn model_info(&self) -> Result<Value> {
        self.thinking_selection.read().map(|(model, _)| model)
    }

    /// Models configured for Ctrl+P-style model cycling, in resolution order.
    /// An empty list means cycling uses every authenticated model.
    pub fn scoped_models(&self) -> &[ScopedModel] {
        &self.scoped_models
    }

    /// Replace the model scope used by cycling for this session.
    ///
    /// The new scope applies to the next cycle; an empty list restores the
    /// full authenticated model order.
    pub fn set_scoped_models(&mut self, models: Vec<ScopedModel>) {
        self.scoped_models = models;
    }
}

#[cfg(test)]
mod model_metadata_tests {
    use super::*;
    use crate::runtime::model_catalog::{ModelCapabilities, ModelCost};
    use serde_json::json;

    fn record(
        id: &str,
        compat: Option<serde_json::Value>,
        extra: serde_json::Value,
    ) -> ModelRecord {
        ModelRecord {
            provider: "openai".to_owned(),
            id: id.to_owned(),
            name: id.to_owned(),
            api: "openai-responses".to_owned(),
            base_url: None,
            context_window: 128_000,
            max_output_tokens: 16_384,
            capabilities: ModelCapabilities {
                input_modalities: vec!["text".to_owned()],
                output_modalities: vec!["text".to_owned()],
                reasoning: true,
                tools: Some(true),
                structured_output: Some(true),
            },
            cost: ModelCost::default(),
            thinking_level_map: None,
            prompt_cache: None,
            input_limits: None,
            headers: Default::default(),
            compat,
            extra: serde_json::from_value(extra).expect("extra is a map"),
        }
    }

    #[test]
    fn catalog_metadata_decides_fast_and_persistent_for_renamed_models() {
        // A renamed model keeps its behavior through catalog data instead of
        // the bundled id lists.
        let fast = record(
            "renamed-model",
            None,
            json!({"fastDescription": "Priority tier, higher API cost"}),
        );
        assert_eq!(
            fast.fast_description(),
            Some("Priority tier, higher API cost")
        );
        assert!(fast.supports_fast());

        let persistent = record(
            "renamed-model",
            Some(json!({"supportsPersistent": true})),
            json!({}),
        );
        assert!(persistent.supports_persistent());

        let revoked = record(
            "renamed-model",
            Some(json!({"supportsPersistent": false})),
            json!({}),
        );
        assert!(!revoked.supports_persistent());

        // Bundled records without metadata keep the documented behavior.
        let bundled = record("gpt-6.3-astra", None, json!({}));
        assert!(bundled.supports_persistent());
        assert!(record("gpt-6.2-sol", None, json!({})).supports_fast());
        assert!(
            record("gpt-5.4", None, json!({}))
                .fast_description()
                .is_none()
        );
    }
}

#[cfg(test)]
mod model_cycle_tests {
    use super::*;
    use crate::runtime::model_selection::{clamp_thinking_level, scoped_model_cycle_index};

    fn scoped(provider: &str, model_id: &str) -> ScopedModel {
        ScopedModel {
            provider: provider.to_owned(),
            model_id: model_id.to_owned(),
            thinking_level: None,
        }
    }

    #[test]
    fn scoped_cycle_walks_only_scoped_models_and_wraps_both_directions() {
        let models = [
            scoped("anthropic", "claude-sonnet-4-5"),
            scoped("openai", "gpt-6.1-sol"),
            scoped("google", "gemini-4-argon"),
        ];

        let forward = scoped_model_cycle_index(
            &models,
            "openai",
            "gpt-6.1-sol",
            ModelCycleDirection::Forward,
        )
        .map(|index| models[index].model_id.as_str());
        assert_eq!(forward, Some("gemini-4-argon"));

        let forward_wrap = scoped_model_cycle_index(
            &models,
            "google",
            "gemini-4-argon",
            ModelCycleDirection::Forward,
        )
        .map(|index| models[index].model_id.as_str());
        assert_eq!(forward_wrap, Some("claude-sonnet-4-5"));

        let backward = scoped_model_cycle_index(
            &models,
            "openai",
            "gpt-6.1-sol",
            ModelCycleDirection::Backward,
        )
        .map(|index| models[index].model_id.as_str());
        assert_eq!(backward, Some("claude-sonnet-4-5"));

        let backward_wrap = scoped_model_cycle_index(
            &models,
            "anthropic",
            "claude-sonnet-4-5",
            ModelCycleDirection::Backward,
        )
        .map(|index| models[index].model_id.as_str());
        assert_eq!(backward_wrap, Some("gemini-4-argon"));
    }

    #[test]
    fn scoped_cycle_enters_at_either_end_when_the_current_model_is_outside_the_scope() {
        let models = [scoped("anthropic", "a"), scoped("openai", "b")];

        let forward =
            scoped_model_cycle_index(&models, "other", "outside", ModelCycleDirection::Forward);
        assert_eq!(forward, Some(0));

        let backward =
            scoped_model_cycle_index(&models, "other", "outside", ModelCycleDirection::Backward);
        assert_eq!(backward, Some(1));

        let single = [scoped("anthropic", "a")];
        assert_eq!(
            scoped_model_cycle_index(&single, "anthropic", "a", ModelCycleDirection::Forward),
            None
        );
        assert_eq!(
            scoped_model_cycle_index(&single, "other", "outside", ModelCycleDirection::Backward),
            Some(0)
        );
    }

    #[test]
    fn scoped_thinking_override_is_clamped_to_the_target_model() {
        let target_levels = ["off", "minimal", "low"];
        assert_eq!(clamp_thinking_level("high", &target_levels), "low");
        assert_eq!(clamp_thinking_level("xhigh", &target_levels), "low");
        assert_eq!(clamp_thinking_level("max", &["off", "minimal"]), "minimal");
        assert_eq!(clamp_thinking_level("off", &target_levels), "off");
    }
}
