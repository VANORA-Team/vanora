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

/// The Fast option's description from the [OpenAI Codex model catalog].
///
/// [OpenAI Codex model catalog]: https://github.com/openai/codex/blob/6c0cee502d215e5df2dd9a303cf2e252229c9e12/codex-rs/models-manager/models.json
pub fn codex_model_fast_description(provider_id: &str, model_id: &str) -> Option<&'static str> {
    if provider_id != "openai-codex" {
        return None;
    }
    match model_id {
        "gpt-6-astra" | "gpt-6.1-sol" | "gpt-6.2-astra" | "gpt-6.2-sol" => {
            Some("2x speed, increased usage")
        }
        "gpt-6-luna" | "gpt-6-sol" | "gpt-6.1-terra" => Some("1.5x speed"),
        "gpt-5.5" | "gpt-5.6-luna" | "gpt-5.6-sol" | "gpt-5.6-terra" => {
            Some("1.5x speed, increased usage")
        }
        _ => None,
    }
}

/// Whether the OpenAI Codex model catalog advertises the priority tier for the model.
pub fn codex_model_supports_fast(provider_id: &str, model_id: &str) -> bool {
    codex_model_fast_description(provider_id, model_id).is_some()
}

impl ModelRecord {
    /// Whether this model accepts the Fast serving tier on its configured API.
    pub fn supports_fast(&self) -> bool {
        self.api == "openai-codex-responses" && codex_model_supports_fast(&self.provider, &self.id)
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

/// Cloneable slot used by RPC frontends to request a model or thinking switch
/// while the session is owned by an in-flight agent run. The agent applies the
/// stored request at the next turn boundary, before its next provider request.
#[derive(Clone, Debug, Default)]
pub struct PendingSwitchHandle {
    pub(crate) state: Arc<Mutex<PendingSwitchState>>,
}

impl PendingSwitchHandle {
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
        let model_config = ModelConfig::load_default_shared()?;
        let model = model_config
            .chat_models(provider_id)?
            .into_iter()
            .find(|model| model.id == model_id)
            .or_else(|| model_catalog::find_model(provider_id, model_id))
            .with_context(|| format!("Model not found: {provider_id}/{model_id}"))?;
        let value = model_info_with_speed(
            model.to_pi_model_value()?,
            selected_model_speed(&model, speed)?,
        );
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.model = Some(PendingModelSwitch {
            provider_id: provider_id.to_owned(),
            model_id: model_id.to_owned(),
            speed,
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

    /// Remember a thinking selection for the next turn. Protocol decoding
    /// already restricts level names to the supported set.
    pub fn request_thinking(&self, selection: ThinkingSelection) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.thinking = Some(selection);
        state.cycle_thinking = false;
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

    /// List the Pi-shaped chat models available to this session's credential
    /// snapshot, in provider registry order.
    pub async fn available_models(&self) -> Result<Vec<Value>> {
        self.configured_model_snapshot()
            .await?
            .into_iter()
            .flat_map(|provider| provider.models)
            .map(|model| {
                let mut value = model.to_pi_model_value()?;
                value["supportsFast"] = Value::Bool(model.supports_fast());
                Ok(value)
            })
            .collect()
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
        let inherited_level = match self.thinking_selection {
            ThinkingSelection::Off => "off",
            ThinkingSelection::Level(level) => thinking_level_name(level),
            ThinkingSelection::Unspecified => self
                .configured_reasoning
                .or(self.request_options.reasoning)
                .map(thinking_level_name)
                .unwrap_or("medium"),
        };
        let requested_level = match pinned_thinking_level {
            Some(ThinkingSelection::Off) => "off".to_owned(),
            Some(ThinkingSelection::Level(level)) => thinking_level_name(level).to_owned(),
            Some(ThinkingSelection::Unspecified) | None => inherited_level.to_owned(),
        };
        let model = self.set_model(&provider_id, &model_id).await?;

        let levels = self.available_thinking_levels()?;
        let available: Vec<_> = levels.iter().map(String::as_str).collect();
        let thinking_level = clamp_thinking_level(&requested_level, &available);
        self.set_thinking_selection(thinking_selection_from_name(thinking_level))?;
        let thinking_level = self
            .request_options
            .reasoning
            .map(thinking_level_name)
            .unwrap_or("off");
        Ok(Some(serde_json::json!({
            "model": model,
            "thinkingLevel": thinking_level,
            "isScoped": is_scoped,
        })))
    }

    /// Return supported Pi thinking levels for the active model.
    pub fn available_thinking_levels(&self) -> Result<Vec<String>> {
        let levels = self
            .current_model_record()?
            .map(|model| supported_thinking_levels(&model))
            .unwrap_or_else(|| vec!["off"]);
        Ok(levels.into_iter().map(str::to_owned).collect())
    }

    /// Advance the active model's thinking level in Pi's supported-level order.
    /// Returns `None` when the model does not advertise reasoning support.
    pub fn cycle_thinking_level(&mut self) -> Result<Option<String>> {
        let model = self.current_model_record()?;
        let Some(next_level) = next_thinking_level(model.as_ref(), self.request_options.reasoning)
        else {
            return Ok(None);
        };
        self.set_thinking_selection(thinking_selection_from_name(next_level))?;
        Ok(Some(next_level.to_owned()))
    }

    pub(crate) fn current_model_record(&self) -> Result<Option<ModelRecord>> {
        let (provider_id, _, model_id) = self.provider.history_identity();
        model_record_for_identity(provider_id, model_id)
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
                .request_model_with_speed(provider_id, model_id, speed);
        }
        if !queue.steering.is_empty() || !queue.follow_up.is_empty() {
            anyhow::bail!("cannot set model while the session is running");
        }

        self.pending_switch.clear_model();
        let mut switch = prepare_model_switch(
            provider_id,
            model_id,
            &self.request_options,
            self.thinking_selection,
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
        let effective_selection =
            normalized_thinking_selection(self.thinking_selection, Some(&switch.model));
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
        if effective_selection != self.thinking_selection
            && let Some(data) = thinking_selection_entry(effective_selection)
        {
            append_session_entry(
                self.persistence.as_ref(),
                &self.read_snapshot,
                "thinking_level_change",
                data,
            )?;
        }
        if !identity_changed && effective_selection != self.thinking_selection {
            self.pending_switch.clear_thinking();
        }

        // Signing in can change the credential without changing the selected model.
        self.provider = switch.provider_client;
        self.subagent_config = switch.subagent_config;
        self.configured_reasoning = switch.configured_reasoning;
        self.request_options = switch.request_options;
        self.thinking_selection = effective_selection;
        self.credential_type = switch.credential_type;
        Ok(model_info_with_speed(switch.model_value, speed))
    }

    /// Return the Pi-shaped description of the model selected for this
    /// session's subsequent requests.
    pub fn model_info(&self) -> Result<Value> {
        let (provider, api, model) = self.provider.history_identity();
        Ok(model_info_with_speed(
            model_info_value(
                self.provider.model_record(),
                provider,
                model,
                Some(api),
                self.credential_type.as_deref(),
            )?,
            self.request_options.model_speed,
        ))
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
mod model_cycle_tests {
    use super::*;
    use crate::runtime::model_selection::{
        clamp_thinking_level, model_cycle_index, scoped_model_cycle_index,
    };

    #[test]
    fn backward_cycle_returns_the_previous_model_and_wraps() {
        let models = ["model-a", "model-b", "model-c"];

        let previous = model_cycle_index(models.len(), Some(1), ModelCycleDirection::Backward)
            .map(|index| models[index]);
        assert_eq!(previous, Some("model-a"));

        let wrapped = model_cycle_index(models.len(), Some(0), ModelCycleDirection::Backward)
            .map(|index| models[index]);
        assert_eq!(wrapped, Some("model-c"));

        let forward = model_cycle_index(models.len(), Some(2), ModelCycleDirection::Forward)
            .map(|index| models[index]);
        assert_eq!(forward, Some("model-a"));

        assert_eq!(
            model_cycle_index(1, Some(0), ModelCycleDirection::Backward),
            None
        );
    }

    #[test]
    fn backward_cycle_clamps_thinking_to_the_previous_model_levels() {
        let previous_model_levels = ["off", "minimal", "low"];
        assert_eq!(clamp_thinking_level("high", &previous_model_levels), "low");
        assert_eq!(clamp_thinking_level("xhigh", &previous_model_levels), "low");
        assert_eq!(clamp_thinking_level("off", &previous_model_levels), "off");
        assert_eq!(clamp_thinking_level("high", &["off"]), "off");
    }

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
