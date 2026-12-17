//! Capability and entrypoint registration builder returned by `activate`.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Concurrency contract for a plugin-contributed tool.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExecutionMode {
    #[default]
    Sequential,
    Parallel,
}

/// Specification for a model-callable tool contributed by a plugin.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolSpec {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub description: String,
    #[serde(default = "default_parameters")]
    pub parameters: Value,
    #[serde(default)]
    pub execution_mode: ExecutionMode,
}

fn default_parameters() -> Value {
    json!({ "type": "object" })
}

impl ToolSpec {
    pub fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            label: None,
            description: description.into(),
            parameters: default_parameters(),
            execution_mode: ExecutionMode::Sequential,
        }
    }

    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    pub fn parameters(mut self, parameters: Value) -> Self {
        self.parameters = parameters;
        self
    }

    pub fn execution_mode(mut self, mode: ExecutionMode) -> Self {
        self.execution_mode = mode;
        self
    }
}

/// Specification for a slash command contributed by a plugin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandSpec {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument_hint: Option<String>,
}

impl CommandSpec {
    pub fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            argument_hint: None,
        }
    }

    pub fn argument_hint(mut self, hint: impl Into<String>) -> Self {
        self.argument_hint = Some(hint.into());
        self
    }
}

/// Lifecycle and agent-loop hook events supported by `vanora:plugin@2.0.0`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookEvent {
    SessionStart,
    SessionShutdown,
    Input,
    BeforeAgentStart,
    BeforeTurn,
    BeforeCompact,
    ToolCall,
    ToolResult,
    AgentStart,
    AgentEnd,
    AgentSettled,
    TurnStart,
    TurnEnd,
    MessageStart,
    MessageUpdate,
    MessageEnd,
    ToolExecutionStart,
    ToolExecutionUpdate,
    ToolExecutionEnd,
    Scheduled,
    ContextBuild,
}

impl HookEvent {
    /// Canonical `snake_case` wire name used in registration JSON and `on-hook`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SessionStart => "session_start",
            Self::SessionShutdown => "session_shutdown",
            Self::Input => "input",
            Self::BeforeAgentStart => "before_agent_start",
            Self::BeforeTurn => "before_turn",
            Self::BeforeCompact => "before_compact",
            Self::ToolCall => "tool_call",
            Self::ToolResult => "tool_result",
            Self::AgentStart => "agent_start",
            Self::AgentEnd => "agent_end",
            Self::AgentSettled => "agent_settled",
            Self::TurnStart => "turn_start",
            Self::TurnEnd => "turn_end",
            Self::MessageStart => "message_start",
            Self::MessageUpdate => "message_update",
            Self::MessageEnd => "message_end",
            Self::ToolExecutionStart => "tool_execution_start",
            Self::ToolExecutionUpdate => "tool_execution_update",
            Self::ToolExecutionEnd => "tool_execution_end",
            Self::Scheduled => "scheduled",
            Self::ContextBuild => "context_build",
        }
    }

    /// Parse a hook event from either `snake_case` or `kebab-case`.
    pub fn from_event_str(value: &str) -> Option<Self> {
        Some(match value {
            "session_start" | "session-start" => Self::SessionStart,
            "session_shutdown" | "session-shutdown" => Self::SessionShutdown,
            "input" => Self::Input,
            "before_agent_start" | "before-agent-start" => Self::BeforeAgentStart,
            "before_turn" | "before-turn" => Self::BeforeTurn,
            "before_compact" | "before-compact" => Self::BeforeCompact,
            "tool_call" | "tool-call" => Self::ToolCall,
            "tool_result" | "tool-result" => Self::ToolResult,
            "agent_start" | "agent-start" => Self::AgentStart,
            "agent_end" | "agent-end" => Self::AgentEnd,
            "agent_settled" | "agent-settled" => Self::AgentSettled,
            "turn_start" | "turn-start" => Self::TurnStart,
            "turn_end" | "turn-end" => Self::TurnEnd,
            "message_start" | "message-start" => Self::MessageStart,
            "message_update" | "message-update" => Self::MessageUpdate,
            "message_end" | "message-end" => Self::MessageEnd,
            "tool_execution_start" | "tool-execution-start" => Self::ToolExecutionStart,
            "tool_execution_update" | "tool-execution-update" => Self::ToolExecutionUpdate,
            "tool_execution_end" | "tool-execution-end" => Self::ToolExecutionEnd,
            "scheduled" => Self::Scheduled,
            "context_build" | "context-build" => Self::ContextBuild,
            _ => return None,
        })
    }
}

/// Pluggable runtime subsystem seams supported by `vanora:plugin@2.0.0`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeamKind {
    ModelProvider,
    WorkspaceBackend,
    CommandExecutor,
    PermissionReviewer,
    ContextIndexer,
    ImChannel,
}

impl SeamKind {
    /// Canonical `snake_case` wire name used in registration JSON and `invoke-seam`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ModelProvider => "model_provider",
            Self::WorkspaceBackend => "workspace_backend",
            Self::CommandExecutor => "command_executor",
            Self::PermissionReviewer => "permission_reviewer",
            Self::ContextIndexer => "context_indexer",
            Self::ImChannel => "im_channel",
        }
    }

    /// Parse a seam kind from either `snake_case` or `kebab-case`.
    pub fn from_seam_str(value: &str) -> Option<Self> {
        Some(match value {
            "model_provider" | "model-provider" => Self::ModelProvider,
            "workspace_backend" | "workspace-backend" => Self::WorkspaceBackend,
            "command_executor" | "command-executor" => Self::CommandExecutor,
            "permission_reviewer" | "permission-reviewer" => Self::PermissionReviewer,
            "context_indexer" | "context-indexer" => Self::ContextIndexer,
            "im_channel" | "im-channel" => Self::ImChannel,
            _ => return None,
        })
    }
}

/// Declarative TUI panel registration contributed by a backend plugin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TuiPanelSpec {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub slots: Vec<String>,
}

impl TuiPanelSpec {
    pub fn new(id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            slots: Vec::new(),
        }
    }

    pub fn slots<I, S>(mut self, slots: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.slots = slots.into_iter().map(Into::into).collect();
        self
    }
}

/// Serialized registration payload returned from `activate`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Registrations {
    #[serde(default)]
    pub tools: Vec<ToolSpec>,
    #[serde(default)]
    pub commands: Vec<CommandSpec>,
    #[serde(default)]
    pub events: Vec<HookEvent>,
    #[serde(default)]
    pub seams: Vec<SeamKind>,
    #[serde(default)]
    pub tui_panels: Vec<TuiPanelSpec>,
}

/// Builder passed to `Plugin::register` to declare tools, commands, hooks, seams, and TUI panels.
#[derive(Clone, Debug, Default)]
pub struct Registrar {
    registrations: Registrations,
}

impl Registrar {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a model-callable tool.
    pub fn tool(&mut self, spec: ToolSpec) -> &mut Self {
        self.registrations.tools.push(spec);
        self
    }

    /// Register a slash command.
    pub fn command(&mut self, spec: CommandSpec) -> &mut Self {
        self.registrations.commands.push(spec);
        self
    }

    /// Subscribe to a lifecycle or agent-loop hook event.
    pub fn on(&mut self, event: HookEvent) -> &mut Self {
        if !self.registrations.events.contains(&event) {
            self.registrations.events.push(event);
        }
        self
    }

    /// Register an implementation of a runtime subsystem seam.
    pub fn seam(&mut self, seam: SeamKind) -> &mut Self {
        if !self.registrations.seams.contains(&seam) {
            self.registrations.seams.push(seam);
        }
        self
    }

    /// Register a declarative TUI panel surface.
    pub fn tui_panel(&mut self, panel: TuiPanelSpec) -> &mut Self {
        self.registrations.tui_panels.push(panel);
        self
    }

    /// Consume the builder and return the structured registration payload.
    pub fn finish(self) -> Registrations {
        self.registrations
    }
}
