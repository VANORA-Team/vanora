//! Pi-compatible model scope pattern resolution for `--models` and `enabledModels`.
//!
//! Pi resolves patterns in declaration order against the authenticated model
//! catalogue. Explicit `provider/model` references and fuzzy id/name matches are
//! tried before glob matching, and a `:<thinking>` suffix pins the level for the
//! matched models. The first pattern that resolves a model owns its thinking
//! level; later duplicates are ignored.

use std::collections::{BTreeSet, HashMap, HashSet};

use globset::{GlobBuilder, GlobMatcher};

use crate::runtime::{ModelRecord, ThinkingLevel, ThinkingSelection};

/// A model selected by a scope pattern, with an optional pinned thinking level.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScopedModel {
    pub provider: String,
    pub model_id: String,
    /// `None` inherits the session's current thinking level when switching.
    /// `Some(ThinkingSelection::Off)` explicitly disables reasoning.
    pub thinking_level: Option<ThinkingSelection>,
}

impl From<&ScopedModel> for crate::protocol::RpcScopedModel {
    fn from(model: &ScopedModel) -> Self {
        use crate::protocol::RpcThinkingLevel;
        let thinking_level = match model.thinking_level {
            None | Some(ThinkingSelection::Unspecified) => None,
            Some(ThinkingSelection::Off) => Some(RpcThinkingLevel::Off),
            Some(ThinkingSelection::Level(level)) => Some(match level {
                ThinkingLevel::Minimal => RpcThinkingLevel::Minimal,
                ThinkingLevel::Low => RpcThinkingLevel::Low,
                ThinkingLevel::Medium => RpcThinkingLevel::Medium,
                ThinkingLevel::High => RpcThinkingLevel::High,
                ThinkingLevel::Xhigh => RpcThinkingLevel::Xhigh,
                ThinkingLevel::Max => RpcThinkingLevel::Max,
                ThinkingLevel::Persistent => RpcThinkingLevel::Persistent,
            }),
        };
        Self {
            provider: model.provider.clone(),
            model_id: model.model_id.clone(),
            thinking_level,
        }
    }
}

impl From<crate::protocol::RpcScopedModel> for ScopedModel {
    fn from(model: crate::protocol::RpcScopedModel) -> Self {
        use crate::protocol::RpcThinkingLevel;
        Self {
            provider: model.provider,
            model_id: model.model_id,
            thinking_level: model.thinking_level.map(|level| match level {
                RpcThinkingLevel::Off => ThinkingSelection::Off,
                RpcThinkingLevel::Minimal => ThinkingSelection::Level(ThinkingLevel::Minimal),
                RpcThinkingLevel::Low => ThinkingSelection::Level(ThinkingLevel::Low),
                RpcThinkingLevel::Medium => ThinkingSelection::Level(ThinkingLevel::Medium),
                RpcThinkingLevel::High => ThinkingSelection::Level(ThinkingLevel::High),
                RpcThinkingLevel::Xhigh => ThinkingSelection::Level(ThinkingLevel::Xhigh),
                RpcThinkingLevel::Max => ThinkingSelection::Level(ThinkingLevel::Max),
                RpcThinkingLevel::Persistent => ThinkingSelection::Level(ThinkingLevel::Persistent),
            }),
        }
    }
}

/// Encode a scope in the order the model cycle uses for an enabledModels setting.
pub fn scoped_model_patterns(models: &[ScopedModel]) -> Vec<String> {
    models
        .iter()
        .map(|model| {
            let key = format!("{}/{}", model.provider, model.model_id);
            match model
                .thinking_level
                .and_then(crate::runtime::model_selection::thinking_selection_level_name)
            {
                Some(level) => format!("{key}:{level}"),
                None => key,
            }
        })
        .collect()
}

/// The current user's saved scope, shared by a frontend's session constructors.
pub struct ScopedModelDefaults {
    path: std::path::PathBuf,
    saved: std::sync::RwLock<Option<Vec<ScopedModel>>>,
}

impl ScopedModelDefaults {
    pub fn new(path: std::path::PathBuf) -> Self {
        Self {
            path,
            saved: std::sync::RwLock::new(None),
        }
    }

    /// Return the last scope saved by this frontend, including an explicit clear.
    pub fn saved(&self) -> Option<Vec<ScopedModel>> {
        self.saved
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn save(&self, models: &[ScopedModel]) -> anyhow::Result<()> {
        // Keep the synced user file and future session defaults in the same write order.
        let mut saved = self
            .saved
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if models.is_empty() {
            crate::runtime::clear_enabled_models_at(&self.path)?;
        } else {
            crate::runtime::persist_enabled_models_at(&self.path, &scoped_model_patterns(models))?;
        }
        *saved = Some(models.to_vec());
        Ok(())
    }
}

/// Classification of a model scope warning.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModelScopeDiagnosticCode {
    NoMatch,
    InvalidThinkingLevel,
    Ambiguous,
}

impl ModelScopeDiagnosticCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoMatch => "no-match",
            Self::InvalidThinkingLevel => "invalid-thinking-level",
            Self::Ambiguous => "ambiguous",
        }
    }
}

/// A warning produced while resolving one scope pattern.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModelScopeDiagnostic {
    pub code: ModelScopeDiagnosticCode,
    pub pattern: String,
    pub message: String,
}

/// Resolved scope entries and the warnings emitted for patterns that did not
/// resolve cleanly.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ResolvedModelScope {
    pub models: Vec<ScopedModel>,
    pub diagnostics: Vec<ModelScopeDiagnostic>,
}

impl crate::runtime::RunConfig {
    /// Resolve a startup scope using the same runtime credentials as model cycling.
    pub async fn resolve_model_scope(
        &self,
        patterns: &[String],
    ) -> anyhow::Result<ResolvedModelScope> {
        let overrides = HashMap::from([(
            self.provider.id().to_owned(),
            crate::runtime::session_config::RuntimeProviderOverrides::from(self),
        )]);
        let models = crate::runtime::model_selection::configured_model_snapshot(&overrides)
            .await?
            .into_iter()
            .flat_map(|provider| provider.models)
            .collect::<Vec<_>>();
        Ok(resolve_model_scope(patterns, &models))
    }
}

/// Resolve `patterns` against the supplied authenticated models.
///
/// Entries keep pattern order, duplicate provider/model identities are dropped
/// (first occurrence wins), and patterns that match no model only produce a
/// diagnostic.
pub fn resolve_model_scope(patterns: &[String], models: &[ModelRecord]) -> ResolvedModelScope {
    let mut scope = ResolvedModelScope::default();
    for pattern in patterns {
        if has_glob_characters(pattern) {
            resolve_glob_pattern(pattern, models, &mut scope);
        } else {
            resolve_reference_pattern(pattern, models, &mut scope);
        }
    }
    scope
}

fn resolve_glob_pattern(pattern: &str, models: &[ModelRecord], scope: &mut ResolvedModelScope) {
    let thinking = split_thinking_suffix(pattern);
    let (glob_pattern, thinking_level) = match thinking {
        Some((base, level)) => (base, Some(level)),
        None => (pattern, None),
    };

    // Model ids such as `bracketed-model[1m]` are not necessarily globs, so an
    // exact reference wins before expanding the glob.
    let matches = match resolve_reference(glob_pattern, models, ThinkingSuffixMode::None, false) {
        Some(ReferenceResult::Resolved { model, .. }) => vec![model],
        Some(ReferenceResult::Ambiguous { candidates, .. }) => {
            push_ambiguous_diagnostic(pattern, &candidates, models, scope);
            candidates
        }
        None => match compile_glob(glob_pattern) {
            Some(matcher) => models
                .iter()
                .enumerate()
                .filter(|(_, model)| {
                    matcher.is_match(format!("{}/{}", model.provider, model.id))
                        || matcher.is_match(&model.id)
                })
                .map(|(index, _)| index)
                .collect(),
            None => Vec::new(),
        },
    };

    if matches.is_empty() {
        push_no_match_diagnostic(pattern, scope);
        return;
    }
    for index in matches {
        add_model(scope, models, index, thinking_level);
    }
}

fn resolve_reference_pattern(
    pattern: &str,
    models: &[ModelRecord],
    scope: &mut ResolvedModelScope,
) {
    let Some(result) = resolve_reference(pattern, models, ThinkingSuffixMode::Lenient, true) else {
        push_no_match_diagnostic(pattern, scope);
        return;
    };
    if let Some(warning) = result.warning() {
        scope.diagnostics.push(ModelScopeDiagnostic {
            code: ModelScopeDiagnosticCode::InvalidThinkingLevel,
            pattern: pattern.to_owned(),
            message: warning.to_owned(),
        });
    }
    let thinking_level = result.thinking_level();
    let matches = match result {
        ReferenceResult::Resolved { model, .. } => vec![model],
        ReferenceResult::Ambiguous { candidates, .. } => {
            push_ambiguous_diagnostic(pattern, &candidates, models, scope);
            candidates
        }
    };
    for index in matches {
        add_model(scope, models, index, thinking_level);
    }
}

fn add_model(
    scope: &mut ResolvedModelScope,
    models: &[ModelRecord],
    index: usize,
    thinking_level: Option<ThinkingSelection>,
) {
    let model = &models[index];
    if scope
        .models
        .iter()
        .any(|scoped| scoped.provider == model.provider && scoped.model_id == model.id)
    {
        return;
    }
    scope.models.push(ScopedModel {
        provider: model.provider.clone(),
        model_id: model.id.clone(),
        thinking_level,
    });
}

fn push_no_match_diagnostic(pattern: &str, scope: &mut ResolvedModelScope) {
    scope.diagnostics.push(ModelScopeDiagnostic {
        code: ModelScopeDiagnosticCode::NoMatch,
        pattern: pattern.to_owned(),
        message: format!("No models match pattern \"{pattern}\""),
    });
}

fn push_ambiguous_diagnostic(
    pattern: &str,
    candidates: &[usize],
    models: &[ModelRecord],
    scope: &mut ResolvedModelScope,
) {
    let providers: BTreeSet<&str> = candidates
        .iter()
        .map(|index| models[*index].provider.as_str())
        .collect();
    let providers = providers.into_iter().collect::<Vec<_>>().join(", ");
    scope.diagnostics.push(ModelScopeDiagnostic {
        code: ModelScopeDiagnosticCode::Ambiguous,
        pattern: pattern.to_owned(),
        message: format!(
            "Pattern \"{pattern}\" matches several providers: {providers}. Use provider/id to choose one."
        ),
    });
}

fn has_glob_characters(pattern: &str) -> bool {
    pattern.contains('*') || pattern.contains('?') || pattern.contains('[')
}

fn compile_glob(pattern: &str) -> Option<GlobMatcher> {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .case_insensitive(true)
        .build()
        .ok()
        .map(|glob| glob.compile_matcher())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ThinkingSuffixMode {
    None,
    Strict,
    Lenient,
}

#[derive(Clone, Debug)]
enum ReferenceResult {
    Resolved {
        model: usize,
        thinking_level: Option<ThinkingSelection>,
        warning: Option<String>,
    },
    Ambiguous {
        candidates: Vec<usize>,
        thinking_level: Option<ThinkingSelection>,
        warning: Option<String>,
    },
}

impl ReferenceResult {
    fn thinking_level(&self) -> Option<ThinkingSelection> {
        match self {
            Self::Resolved { thinking_level, .. } | Self::Ambiguous { thinking_level, .. } => {
                *thinking_level
            }
        }
    }

    fn warning(&self) -> Option<&str> {
        match self {
            Self::Resolved { warning, .. } | Self::Ambiguous { warning, .. } => warning.as_deref(),
        }
    }

    fn with_thinking(self, level: ThinkingSelection) -> Self {
        match self {
            Self::Resolved { model, warning, .. } => {
                let thinking_level = warning.is_none().then_some(level);
                Self::Resolved {
                    model,
                    thinking_level,
                    warning,
                }
            }
            Self::Ambiguous {
                candidates,
                warning,
                ..
            } => {
                let thinking_level = warning.is_none().then_some(level);
                Self::Ambiguous {
                    candidates,
                    thinking_level,
                    warning,
                }
            }
        }
    }

    fn with_invalid_suffix_warning(self, suffix: &str, pattern: &str) -> Self {
        let warning = Some(format!(
            "Invalid thinking level \"{suffix}\" in pattern \"{pattern}\". Using default instead."
        ));
        match self {
            Self::Resolved { model, .. } => Self::Resolved {
                model,
                thinking_level: None,
                warning,
            },
            Self::Ambiguous { candidates, .. } => Self::Ambiguous {
                candidates,
                thinking_level: None,
                warning,
            },
        }
    }
}

fn resolve_reference(
    text: &str,
    models: &[ModelRecord],
    thinking_suffix: ThinkingSuffixMode,
    fuzzy: bool,
) -> Option<ReferenceResult> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    resolve_text(text, models, thinking_suffix, fuzzy)
}

fn resolve_text(
    text: &str,
    models: &[ModelRecord],
    thinking_suffix: ThinkingSuffixMode,
    fuzzy: bool,
) -> Option<ReferenceResult> {
    if let Some(reference) = select_reference(text, models, fuzzy) {
        return Some(reference);
    }
    if fuzzy && let Some(fuzzy) = select_fuzzy(text, models) {
        return Some(fuzzy);
    }
    if thinking_suffix == ThinkingSuffixMode::None {
        return None;
    }

    // A trailing `:<thinking>` is only considered when the full text matches no
    // model, because ids such as OpenRouter's `qwen/qwen3-coder:exacto` contain
    // colons.
    if let Some((base, level)) = split_thinking_suffix(text) {
        return resolve_text(base, models, thinking_suffix, fuzzy)
            .map(|inner| inner.with_thinking(level));
    }
    if thinking_suffix == ThinkingSuffixMode::Strict {
        return None;
    }

    let colon = text.rfind(':')?;
    let suffix = &text[colon + 1..];
    let inner = resolve_text(&text[..colon], models, thinking_suffix, fuzzy)?;
    Some(inner.with_invalid_suffix_warning(suffix, text))
}

fn select_reference(text: &str, models: &[ModelRecord], fuzzy: bool) -> Option<ReferenceResult> {
    let lower_text = text.to_lowercase();
    let raw: Vec<usize> = models
        .iter()
        .enumerate()
        .filter(|(_, model)| model.id.to_lowercase() == lower_text)
        .map(|(index, _)| index)
        .collect();
    let split = split_provider_prefix(text, models);

    let mut named = None;
    if let Some((provider, model_text)) = split {
        let provider_models: Vec<usize> = models
            .iter()
            .enumerate()
            .filter(|(_, model)| model.provider == provider)
            .map(|(index, _)| index)
            .collect();
        let lower_model_text = model_text.to_lowercase();
        named = provider_models
            .iter()
            .copied()
            .find(|index| models[*index].id.to_lowercase() == lower_model_text)
            .or_else(|| {
                raw.iter()
                    .copied()
                    .find(|index| models[*index].provider == provider)
            });
        if named.is_none() && fuzzy {
            named = best_fuzzy_match(
                &fuzzy_matches(&model_text, models, provider_models.iter().copied()),
                models,
            );
        }
    }

    let others: Vec<usize> = raw
        .iter()
        .copied()
        .filter(|index| Some(*index) != named)
        .collect();
    let mut candidates = Vec::with_capacity(others.len() + usize::from(named.is_some()));
    if let Some(named) = named {
        candidates.push(named);
    }
    candidates.extend(others.iter().copied());
    if candidates.is_empty() {
        return None;
    }
    if unique_provider_count(&candidates, models) == 1 {
        return Some(ReferenceResult::Resolved {
            model: candidates[0],
            thinking_level: None,
            warning: None,
        });
    }
    if let Some(named) = named {
        return Some(ReferenceResult::Resolved {
            model: named,
            thinking_level: None,
            warning: None,
        });
    }
    if others.len() == 1 {
        return Some(ReferenceResult::Resolved {
            model: others[0],
            thinking_level: None,
            warning: None,
        });
    }
    Some(ReferenceResult::Ambiguous {
        candidates,
        thinking_level: None,
        warning: None,
    })
}

fn select_fuzzy(text: &str, models: &[ModelRecord]) -> Option<ReferenceResult> {
    let matches = fuzzy_matches(text, models, 0..models.len());
    let best = best_fuzzy_match(&matches, models)?;
    let tied: Vec<usize> = matches
        .iter()
        .copied()
        .filter(|index| models[*index].id == models[best].id)
        .collect();
    if unique_provider_count(&tied, models) == 1 {
        Some(ReferenceResult::Resolved {
            model: best,
            thinking_level: None,
            warning: None,
        })
    } else {
        Some(ReferenceResult::Ambiguous {
            candidates: tied,
            thinking_level: None,
            warning: None,
        })
    }
}

fn fuzzy_matches(
    text: &str,
    models: &[ModelRecord],
    indices: impl IntoIterator<Item = usize>,
) -> Vec<usize> {
    let lower_text = text.to_lowercase();
    indices
        .into_iter()
        .filter(|index| {
            let model = &models[*index];
            model.id.to_lowercase().contains(&lower_text)
                || model.name.to_lowercase().contains(&lower_text)
        })
        .collect()
}

/// Rank precedes the alias and recency tie-breakers so that a cached draft
/// cannot shadow the provider's preferred preset on a partial match.
fn best_fuzzy_match(matches: &[usize], models: &[ModelRecord]) -> Option<usize> {
    matches.iter().copied().max_by_key(|&index| {
        let model = &models[index];
        (
            std::cmp::Reverse(model.rank()),
            is_alias(&model.id),
            &model.id,
        )
    })
}

fn is_alias(id: &str) -> bool {
    id.ends_with("-latest") || !has_dated_suffix(id)
}

fn has_dated_suffix(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() >= 9
        && bytes[bytes.len() - 9] == b'-'
        && bytes[bytes.len() - 8..].iter().all(u8::is_ascii_digit)
}

fn unique_provider_count(indices: &[usize], models: &[ModelRecord]) -> usize {
    let providers: HashSet<&str> = indices
        .iter()
        .map(|index| models[*index].provider.as_str())
        .collect();
    providers.len()
}

fn split_thinking_suffix(text: &str) -> Option<(&str, ThinkingSelection)> {
    let colon = text.rfind(':')?;
    let level = thinking_level_from_name(&text[colon + 1..])?;
    Some((&text[..colon], level))
}

fn thinking_level_from_name(name: &str) -> Option<ThinkingSelection> {
    match name {
        "off" => Some(ThinkingSelection::Off),
        "minimal" => Some(ThinkingSelection::Level(ThinkingLevel::Minimal)),
        "low" => Some(ThinkingSelection::Level(ThinkingLevel::Low)),
        "medium" => Some(ThinkingSelection::Level(ThinkingLevel::Medium)),
        "high" => Some(ThinkingSelection::Level(ThinkingLevel::High)),
        "xhigh" => Some(ThinkingSelection::Level(ThinkingLevel::Xhigh)),
        "max" => Some(ThinkingSelection::Level(ThinkingLevel::Max)),
        "persistent" => Some(ThinkingSelection::Level(ThinkingLevel::Persistent)),
        _ => None,
    }
}

fn split_provider_prefix(text: &str, models: &[ModelRecord]) -> Option<(String, String)> {
    // Provider ids may contain `/` themselves (for example URL-derived ids), so
    // match known ids, longest first.
    let lower_text = text.to_lowercase();
    let mut best: Option<(String, String)> = None;
    for model in models {
        let provider = model.provider.trim();
        if provider.is_empty()
            || best
                .as_ref()
                .is_some_and(|(best_provider, _)| best_provider.len() >= provider.len())
        {
            continue;
        }
        let prefix = provider.to_lowercase();
        let Some(after_prefix) = lower_text.get(prefix.len()..) else {
            continue;
        };
        let Some(slash_offset) = after_prefix.find('/') else {
            continue;
        };
        let slash = prefix.len() + slash_offset;
        let Some(before_slash) = lower_text.get(..slash) else {
            continue;
        };
        if before_slash.trim() != prefix {
            continue;
        }
        let Some(model_text) = text.get(slash + 1..).map(str::trim) else {
            continue;
        };
        if !model_text.is_empty() {
            best = Some((model.provider.clone(), model_text.to_owned()));
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(provider: &str, id: &str, name: &str) -> ModelRecord {
        ModelRecord {
            provider: provider.to_owned(),
            id: id.to_owned(),
            name: name.to_owned(),
            api: "openai-completions".to_owned(),
            base_url: None,
            context_window: 128_000,
            max_output_tokens: 8_192,
            capabilities: Default::default(),
            cost: Default::default(),
            thinking_level_map: None,
            prompt_cache: None,
            input_limits: None,
            headers: Default::default(),
            compat: None,
            extra: Default::default(),
        }
    }

    fn sample_models() -> Vec<ModelRecord> {
        vec![
            model("anthropic", "claude-sonnet-4-5", "Claude Sonnet 4.5"),
            model(
                "anthropic",
                "claude-sonnet-4-5-20250929",
                "Claude Sonnet 4.5 (dated)",
            ),
            model("anthropic", "claude-haiku-4-5", "Claude Haiku 4.5"),
            model("openai", "gpt-6.1-sol", "GPT-6.1 Sol"),
            model("openrouter", "zai/glm-5.3", "GLM 5.3"),
            model("openrouter", "free", "Free Model"),
            model("local", "model[1m]", "Bracketed Model"),
        ]
    }

    fn resolve(patterns: &[&str], models: &[ModelRecord]) -> ResolvedModelScope {
        let patterns = patterns
            .iter()
            .map(|pattern| (*pattern).to_owned())
            .collect::<Vec<_>>();
        resolve_model_scope(&patterns, models)
    }

    fn ids(scope: &ResolvedModelScope) -> Vec<String> {
        scope
            .models
            .iter()
            .map(|model| format!("{}/{}", model.provider, model.model_id))
            .collect()
    }

    fn only(scope: &ResolvedModelScope) -> &ScopedModel {
        assert_eq!(scope.models.len(), 1, "{:?}", scope.models);
        &scope.models[0]
    }

    #[test]
    fn exact_provider_model_and_bare_ids_resolve_case_insensitively() {
        let models = sample_models();

        let qualified = resolve(&["anthropic/claude-sonnet-4-5"], &models);
        assert_eq!(ids(&qualified), ["anthropic/claude-sonnet-4-5"]);
        assert!(qualified.diagnostics.is_empty());

        let bare = resolve(&["CLAUDE-HAIKU-4-5"], &models);
        assert_eq!(ids(&bare), ["anthropic/claude-haiku-4-5"]);
        assert!(bare.diagnostics.is_empty());

        let slash_id = resolve(&["openrouter/zai/glm-5.3"], &models);
        assert_eq!(ids(&slash_id), ["openrouter/zai/glm-5.3"]);
    }

    #[test]
    fn globs_match_qualified_ids_and_bare_model_ids_case_insensitively() {
        let models = sample_models();

        let provider_glob = resolve(&["ANTHROPIC/*"], &models);
        assert_eq!(
            ids(&provider_glob),
            [
                "anthropic/claude-sonnet-4-5",
                "anthropic/claude-sonnet-4-5-20250929",
                "anthropic/claude-haiku-4-5",
            ]
        );

        let bare_glob = resolve(&["*SONNET*"], &models);
        assert_eq!(
            ids(&bare_glob),
            [
                "anthropic/claude-sonnet-4-5",
                "anthropic/claude-sonnet-4-5-20250929",
            ]
        );

        let question_glob = resolve(&["gpt-6.1-so?"], &models);
        assert_eq!(ids(&question_glob), ["openai/gpt-6.1-sol"]);

        // minimatch's `*` stops at `/`, so `provider/*` only matches ids without
        // an embedded slash, matching Pi's `resolveModelScopeFromModels`.
        let nested = resolve(&["openrouter/*"], &models);
        assert_eq!(ids(&nested), ["openrouter/free"]);
    }

    #[test]
    fn thinking_suffixes_pin_exact_and_glob_matches() {
        let models = sample_models();

        let exact = resolve(&["anthropic/claude-sonnet-4-5:high"], &models);
        assert_eq!(
            only(&exact).thinking_level,
            Some(ThinkingSelection::Level(ThinkingLevel::High))
        );

        let off = resolve(&["anthropic/claude-haiku-4-5:off"], &models);
        assert_eq!(only(&off).thinking_level, Some(ThinkingSelection::Off));

        let glob = resolve(&["anthropic/*:low"], &models);
        assert_eq!(glob.models.len(), 3);
        assert!(glob.models.iter().all(
            |model| model.thinking_level == Some(ThinkingSelection::Level(ThinkingLevel::Low))
        ));
    }

    #[test]
    fn invalid_thinking_suffixes_are_dropped_with_a_warning() {
        let models = sample_models();

        let invalid = resolve(&["anthropic/claude-sonnet-4-5:turbo"], &models);
        assert_eq!(ids(&invalid), ["anthropic/claude-sonnet-4-5"]);
        assert_eq!(only(&invalid).thinking_level, None);
        let [diagnostic] = invalid.diagnostics.as_slice() else {
            panic!("expected one diagnostic: {:?}", invalid.diagnostics);
        };
        assert_eq!(
            diagnostic.code,
            ModelScopeDiagnosticCode::InvalidThinkingLevel
        );
        assert_eq!(
            diagnostic.message,
            "Invalid thinking level \"turbo\" in pattern \"anthropic/claude-sonnet-4-5:turbo\". Using default instead."
        );

        let fuzzy_invalid = resolve(&["sonnet:turbo"], &models);
        assert_eq!(ids(&fuzzy_invalid), ["anthropic/claude-sonnet-4-5"]);
        assert_eq!(only(&fuzzy_invalid).thinking_level, None);
        assert_eq!(
            fuzzy_invalid.diagnostics[0].code,
            ModelScopeDiagnosticCode::InvalidThinkingLevel
        );

        let colon_id = resolve(&["openrouter/qwen/qwen3-coder:exacto"], &models);
        assert!(colon_id.models.is_empty());
        assert_eq!(
            colon_id
                .diagnostics
                .iter()
                .map(|diagnostic| diagnostic.code)
                .collect::<Vec<_>>(),
            [ModelScopeDiagnosticCode::NoMatch]
        );
    }

    #[test]
    fn exact_colon_ids_win_before_the_invalid_suffix_fallback() {
        let mut models = sample_models();
        models.push(model(
            "openrouter",
            "qwen/qwen3-coder:exacto",
            "Qwen Coder Exacto",
        ));

        let resolved = resolve(&["openrouter/qwen/qwen3-coder:exacto"], &models);
        assert_eq!(ids(&resolved), ["openrouter/qwen/qwen3-coder:exacto"]);
        assert!(resolved.diagnostics.is_empty());
        assert_eq!(only(&resolved).thinking_level, None);
    }

    #[test]
    fn ambiguous_ids_add_every_provider_and_provider_prefix_disambiguates() {
        let mut models = sample_models();
        models.push(model("other", "claude-sonnet-4-5", "Other Sonnet"));

        let ambiguous = resolve(&["claude-sonnet-4-5"], &models);
        assert_eq!(
            ids(&ambiguous),
            ["anthropic/claude-sonnet-4-5", "other/claude-sonnet-4-5"]
        );
        let [diagnostic] = ambiguous.diagnostics.as_slice() else {
            panic!("expected one diagnostic: {:?}", ambiguous.diagnostics);
        };
        assert_eq!(diagnostic.code, ModelScopeDiagnosticCode::Ambiguous);
        assert_eq!(
            diagnostic.message,
            "Pattern \"claude-sonnet-4-5\" matches several providers: anthropic, other. Use provider/id to choose one."
        );

        let named = resolve(&["anthropic/claude-sonnet-4-5"], &models);
        assert_eq!(ids(&named), ["anthropic/claude-sonnet-4-5"]);
        assert!(named.diagnostics.is_empty());
    }

    #[test]
    fn patterns_resolve_in_order_deduplicate_and_drop_unmatched_entries() {
        let models = sample_models();

        let scope = resolve(
            &[
                "anthropic/*",
                "anthropic/claude-haiku-4-5:high",
                "missing-model",
            ],
            &models,
        );
        assert_eq!(
            ids(&scope),
            [
                "anthropic/claude-sonnet-4-5",
                "anthropic/claude-sonnet-4-5-20250929",
                "anthropic/claude-haiku-4-5",
            ]
        );
        // The first pattern introduced the haiku model without a pinned level.
        assert_eq!(scope.models[2].thinking_level, None);
        let [diagnostic] = scope.diagnostics.as_slice() else {
            panic!("expected one diagnostic: {:?}", scope.diagnostics);
        };
        assert_eq!(diagnostic.code, ModelScopeDiagnosticCode::NoMatch);
        assert_eq!(diagnostic.pattern, "missing-model");
    }

    #[test]
    fn fuzzy_matching_prefers_aliases_over_dated_versions() {
        let models = sample_models();

        let scope = resolve(&["sonnet"], &models);
        assert_eq!(ids(&scope), ["anthropic/claude-sonnet-4-5"]);
        assert!(scope.diagnostics.is_empty());

        let by_name = resolve(&["haiku"], &models);
        assert_eq!(ids(&by_name), ["anthropic/claude-haiku-4-5"]);
    }

    #[test]
    fn bracket_ids_resolve_exactly_before_glob_matching() {
        let models = sample_models();

        let scope = resolve(&["local/model[1m]"], &models);
        assert_eq!(ids(&scope), ["local/model[1m]"]);
        assert!(scope.diagnostics.is_empty());
    }

    #[test]
    fn empty_and_unmatched_globs_report_no_match_without_entries() {
        let models = sample_models();

        let scope = resolve(&["", "nobody/*", "no?match"], &models);
        assert!(scope.models.is_empty());
        assert_eq!(scope.diagnostics.len(), 3);
        assert!(
            scope
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.code == ModelScopeDiagnosticCode::NoMatch)
        );
    }
}
