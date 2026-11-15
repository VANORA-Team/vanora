//! Shared runtime for the Rust Pi command-line application.

mod agent;
mod model;
mod provider;
pub mod tools;

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::Value;

pub use provider::{ProviderApi, ProviderKind, ProviderSpec, all_providers};

/// Runtime inputs used to start a headless agent session.
pub struct RunConfig {
    pub provider: ProviderKind,
    /// Selects the provider-native chat protocol where a provider exposes more than one.
    pub api: Option<ProviderApi>,
    pub model: String,
    pub api_key: String,
    pub base_url: Option<String>,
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
    },
    AgentError {
        message: String,
    },
    AgentEnd,
}

/// A headless conversation runtime. Frontends own presentation and send prompts
/// through this object; conversation state remains in the shared core.
pub struct AgentSession {
    provider: provider::ProviderClient,
    tool_dir: PathBuf,
    messages: Vec<model::Message>,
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
        )?;
        Ok(Self {
            provider,
            tool_dir,
            messages: Vec::new(),
        })
    }

    /// Submit one prompt while retaining prior turns in this conversation.
    pub async fn prompt<F>(&mut self, prompt: String, sink: &mut F) -> Result<()>
    where
        F: FnMut(AgentEvent) -> Result<()>,
    {
        sink(AgentEvent::AgentStart)?;
        let result = agent::run_prompt(
            &self.provider,
            &mut self.messages,
            &self.tool_dir,
            prompt,
            sink,
        )
        .await;
        match result {
            Ok(()) => sink(AgentEvent::AgentEnd),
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
