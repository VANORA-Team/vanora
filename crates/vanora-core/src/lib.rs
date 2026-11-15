//! Shared runtime for the Vanora command-line application.

mod agent;
pub mod classifier;
mod classifier_cloudflare_system_one;
mod classifier_llama_cpp;
mod classifier_openai_decisions;
mod classifier_typesafe;
pub mod images;
mod model;
mod provider;
pub mod tools;

use std::path::PathBuf;
use tokio::sync::watch;

use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::Value;

pub use classifier::{
    ClassifierAnswer, ClassifierApi, ClassifierBoolCriteria, ClassifierChoiceQuestion,
    ClassifierCompat, ClassifierContext, ClassifierCost, ClassifierCostTier, ClassifierFuture,
    ClassifierImage, ClassifierImageInput, ClassifierInputModality, ClassifierModel,
    ClassifierOptions, ClassifierProvider, ClassifierQuestion, ClassifierResult,
    ClassifierScoreQuestion, ClassifierStopReason, ClassifierUsage, ClassifierUsageCost,
};
pub use provider::{ProviderApi, ProviderKind, ProviderSpec, all_providers};
pub use vanora_session::{SessionId, SessionMetadata, SessionStore};

/// Classify structured state through the built-in native classifier API selected by `model.api`.
pub async fn classify(
    model: &ClassifierModel,
    context: &ClassifierContext,
    options: &ClassifierOptions,
) -> ClassifierResult {
    use classifier::ClassifierApi;

    match model.api {
        ClassifierApi::TypesafeSystemOne => {
            classifier_typesafe::TypesafeSystemOneClassifier
                .classify(model, context, options)
                .await
        }
        ClassifierApi::CloudflareWorkersAiSystemOne => {
            classifier_cloudflare_system_one::CloudflareWorkersAiSystemOneClassifier
                .classify(model, context, options)
                .await
        }
        ClassifierApi::LlamaCppClassify => {
            classifier_llama_cpp::LlamaCppClassifier
                .classify(model, context, options)
                .await
        }
        ClassifierApi::OpenAiDecisions => {
            classifier_openai_decisions::OpenAiDecisionsClassifier
                .classify(model, context, options)
                .await
        }
    }
}

/// Token counts reported by a provider for one model response.
/// `input_tokens` excludes the separately reported cache counts; `total_tokens`
/// includes input, output, cache-read, and cache-write tokens.
#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
pub struct ProviderUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub total_tokens: u64,
}

/// Runtime inputs used to start a headless agent session.
pub struct RunConfig {
    pub provider: ProviderKind,
    /// Selects the provider-native chat protocol where a provider exposes more than one.
    pub api: Option<ProviderApi>,
    pub model: String,
    pub api_key: String,
    pub base_url: Option<String>,
    /// Google Cloud project used by Google Vertex when using ADC.
    pub google_cloud_project: Option<String>,
    /// Google Cloud location used by Google Vertex when using ADC.
    pub google_cloud_location: Option<String>,
    pub tool_dir: PathBuf,
}

/// Structured lifecycle and output events emitted by the headless agent runtime.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    AgentStart,
    TurnStart {
        turn: usize,
    },
    TextDelta {
        text: String,
    },
    ToolCallStart {
        id: String,
        name: String,
        input: Value,
    },
    ToolCallEnd {
        id: String,
        name: String,
        content: String,
        is_error: bool,
    },
    TurnEnd {
        turn: usize,
        tool_calls: usize,
        usage: Option<ProviderUsage>,
        stop_reason: Option<String>,
        response_id: Option<String>,
    },
    AgentError {
        message: String,
    },
    AgentCancelled,
    AgentEnd,
}

/// A cloneable signal that asks an in-flight agent prompt to stop.
///
/// Cancellation is cooperative at the agent boundary: provider requests and
/// tools are dropped when possible, and the conversation records an aborted
/// assistant turn before returning successfully.
#[derive(Clone, Debug)]
pub struct CancellationToken {
    cancelled: watch::Sender<bool>,
}

impl CancellationToken {
    /// Create a token that has not been cancelled.
    pub fn new() -> Self {
        let (cancelled, _) = watch::channel(false);
        Self { cancelled }
    }

    /// Request cancellation. This operation is synchronous and idempotent.
    pub fn cancel(&self) {
        self.cancelled.send_replace(true);
    }

    /// Check whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        *self.cancelled.borrow()
    }

    async fn cancelled(&self) {
        let mut receiver = self.cancelled.subscribe();
        loop {
            if *receiver.borrow_and_update() {
                return;
            }
            if receiver.changed().await.is_err() {
                return;
            }
        }
    }
}

impl Default for CancellationToken {
    fn default() -> Self {
        Self::new()
    }
}

/// A headless conversation runtime. Frontends own presentation and send prompts
/// through this object; conversation state remains in the shared core.
pub struct AgentSession {
    provider: provider::ProviderClient,
    tool_dir: PathBuf,
    messages: Vec<model::Message>,
    persistence: Option<Persistence>,
}

struct Persistence {
    store: SessionStore,
    id: SessionId,
}

impl AgentSession {
    /// Construct a new in-memory conversation using explicit credentials and settings.
    pub fn new(config: RunConfig) -> Result<Self> {
        let tool_dir = config.tool_dir.canonicalize().with_context(|| {
            format!(
                "tool directory does not exist: {}",
                config.tool_dir.display()
            )
        })?;
        let provider = provider::ProviderClient::new(
            config.provider,
            config.api,
            &config.model,
            config.api_key,
            config.base_url,
            config.google_cloud_project,
            config.google_cloud_location,
        )?;
        Ok(Self {
            provider,
            tool_dir,
            messages: Vec::new(),
            persistence: None,
        })
    }

    /// Create a persistent conversation in the supplied Vanora session store.
    /// Provider credentials are never included in session metadata.
    pub fn create(config: RunConfig, store: SessionStore) -> Result<Self> {
        let metadata = SessionMetadata::new(serde_json::json!({
            "provider": config.provider.id(),
            "api": config.api.map(ProviderApi::as_str),
            "model": config.model,
        }));
        let mut session = Self::new(config)?;
        let snapshot = store.create(metadata)?;
        let id = snapshot.id;
        session.persistence = Some(Persistence { store, id });
        Ok(session)
    }

    /// Resume the active branch of a persistent Vanora conversation.
    pub fn resume(config: RunConfig, store: SessionStore, id: SessionId) -> Result<Self> {
        let snapshot = store.continue_active(id)?;
        let mut messages = Vec::new();
        for entry in snapshot.active_branch()? {
            if entry.kind != "message" {
                anyhow::bail!("unsupported persisted session entry kind {:?}", entry.kind);
            }
            messages
                .push(serde_json::from_value(entry.data.clone()).with_context(|| {
                    format!("decode persisted conversation entry {}", entry.id)
                })?);
        }

        let mut session = Self::new(config)?;
        session.messages = messages;
        session.persistence = Some(Persistence { store, id });
        Ok(session)
    }

    /// Return this conversation's persistent ID, if it was created or resumed
    /// with a session store.
    pub fn session_id(&self) -> Option<SessionId> {
        self.persistence.as_ref().map(|persistence| persistence.id)
    }

    /// Submit one prompt while retaining prior turns in this conversation.
    pub async fn prompt<F>(&mut self, prompt: String, sink: &mut F) -> Result<()>
    where
        F: FnMut(AgentEvent) -> Result<()>,
    {
        let cancellation = CancellationToken::new();
        self.prompt_with_cancel(prompt, &cancellation, sink).await
    }

    /// Submit one prompt that can be cancelled through a shared token.
    /// User cancellation emits [`AgentEvent::AgentCancelled`] and returns
    /// `Ok(())` after recording the interrupted turn.
    pub async fn prompt_with_cancel<F>(
        &mut self,
        prompt: String,
        cancellation: &CancellationToken,
        sink: &mut F,
    ) -> Result<()>
    where
        F: FnMut(AgentEvent) -> Result<()>,
    {
        sink(AgentEvent::AgentStart)?;
        let Self {
            provider,
            tool_dir,
            messages,
            persistence,
        } = self;
        let mut persist = |message: &model::Message| -> Result<()> {
            if let Some(persistence) = persistence {
                let data = serde_json::to_value(message)?;
                persistence.store.append(persistence.id, "message", data)?;
            }
            Ok(())
        };
        let result = agent::run_prompt(
            provider,
            messages,
            tool_dir,
            prompt,
            cancellation,
            &mut persist,
            sink,
        )
        .await;
        match result {
            Ok(true) => Ok(()),
            Ok(false) => sink(AgentEvent::AgentEnd),
            Err(error) => {
                let _ = sink(AgentEvent::AgentError {
                    message: format!("{error:#}"),
                });
                Err(error)
            }
        }
    }

    /// Number of normalized records retained in this in-memory conversation.
    pub fn message_count(&self) -> usize {
        self.messages.len()
    }
}

/// Runs one prompt through the shared headless conversation runtime.
pub async fn run<F>(config: RunConfig, prompt: String, sink: &mut F) -> Result<()>
where
    F: FnMut(AgentEvent) -> Result<()>,
{
    AgentSession::new(config)?.prompt(prompt, sink).await
}
