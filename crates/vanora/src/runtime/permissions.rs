//! Pure permission policy for tool calls.
//!
//! [`decide`] answers one question: given the session preset, the caller's
//! sandbox boundary, configured rules, and plan-mode state, should a tool call
//! be allowed, asked about, sent to automatic review, or denied? A decision
//! performs no I/O and no OS sandboxing; the caller reports the [`Boundary`] it
//! can actually enforce and the policy only reasons about that report.
//!
//! Rule files are the one opt-in filesystem surface:
//! `~/.vanora/permissions.json` for user rules and
//! `<project>/.vanora/permissions.json` for a deny/ask-only project overlay.

use std::{
    collections::HashSet,
    fmt, fs,
    future::Future,
    path::{Component, Path, PathBuf},
    pin::Pin,
    str::FromStr,
};

use anyhow::{Context, Result, bail, ensure};
use globset::{GlobBuilder, GlobMatcher};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::runtime::CancellationToken;

/// Characters that separate one simple shell command from the next. A command
/// containing any of them (or `$(`) is compound and cannot be proven to be a
/// single allowed prefix.
const SHELL_BOUNDARY_CHARACTERS: &[char] = &[';', '&', '|', '<', '>', '`', '\n', '(', ')'];

/// How much confinement the session's sandbox provides.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxMode {
    ReadOnly,
    WorkspaceWrite,
    DangerFullAccess,
}

impl SandboxMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
            Self::DangerFullAccess => "danger-full-access",
        }
    }

    /// Whether `self` grants strictly broader filesystem/execution access than `other`.
    pub(crate) fn is_more_permissive_than(self, other: Self) -> bool {
        self.permissiveness() > other.permissiveness()
    }

    fn permissiveness(self) -> u8 {
        match self {
            Self::ReadOnly => 0,
            Self::WorkspaceWrite => 1,
            Self::DangerFullAccess => 2,
        }
    }
}

impl fmt::Display for SandboxMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for SandboxMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match normalize_name(value).as_str() {
            "read-only" | "readonly" => Ok(Self::ReadOnly),
            "workspace-write" | "workspacewrite" => Ok(Self::WorkspaceWrite),
            "danger-full-access" | "dangerfullaccess" | "full-access" => Ok(Self::DangerFullAccess),
            _ => Err(format!(
                "unknown sandbox mode {value:?}; expected read-only, workspace-write, or danger-full-access"
            )),
        }
    }
}

fn normalize_name(value: &str) -> String {
    value.trim().to_ascii_lowercase().replace('_', "-")
}

pub use crate::protocol::GranularApprovalPolicy;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApprovalKind {
    Sandbox,
    Rule,
    ProjectMcp,
    ProjectAgents,
}

impl ApprovalKind {
    fn disabled_reason(self) -> &'static str {
        match self {
            Self::Sandbox => "sandbox approvals are disabled",
            Self::Rule => "approval from ask rules is disabled",
            Self::ProjectMcp => "project MCP approval is disabled",
            Self::ProjectAgents => "project agent approval is disabled",
        }
    }
}

/// When a tool call needs approval. The sandbox limits what a call can touch
/// and this policy controls when user consent is required or can be requested.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalPolicy {
    /// Ask (or send to automatic review) when a call cannot run confined.
    OnRequest,
    /// Ask before shell commands outside the user's standing allow rules.
    #[serde(rename = "untrusted")]
    UnlessTrusted,
    /// Configure each available approval flow independently.
    Granular(GranularApprovalPolicy),
    /// Never ask; a call that cannot run confined is refused instead.
    Never,
}

impl ApprovalPolicy {
    /// Approval policies with fixed categories.
    pub const ALL: [Self; 3] = [Self::OnRequest, Self::UnlessTrusted, Self::Never];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OnRequest => "on-request",
            Self::UnlessTrusted => "untrusted",
            Self::Granular(_) => "granular",
            Self::Never => "never",
        }
    }

    /// Whether this policy enables ordinary sandbox approval requests.
    pub fn asks_for_approval(self) -> bool {
        self.approval_denial(ApprovalKind::Sandbox).is_none()
    }

    pub(crate) fn approval_denial(self, kind: ApprovalKind) -> Option<&'static str> {
        match self {
            Self::OnRequest | Self::UnlessTrusted => None,
            Self::Never => Some("the approval policy is `never`"),
            Self::Granular(policy) => {
                let enabled = match kind {
                    ApprovalKind::Sandbox => policy.sandbox_approval,
                    ApprovalKind::Rule => policy.rules,
                    ApprovalKind::ProjectMcp => policy.project_mcp,
                    ApprovalKind::ProjectAgents => policy.project_agents,
                };
                (!enabled).then(|| kind.disabled_reason())
            }
        }
    }
}

impl fmt::Display for ApprovalPolicy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())?;
        if let Self::Granular(policy) = self {
            let mut separator = ":";
            for (enabled, name) in [
                (policy.sandbox_approval, "sandbox-approval"),
                (policy.rules, "rules"),
                (policy.project_mcp, "project-mcp"),
                (policy.project_agents, "project-agents"),
            ] {
                if enabled {
                    write!(formatter, "{separator}{name}")?;
                    separator = ",";
                }
            }
        }
        Ok(())
    }
}

impl FromStr for ApprovalPolicy {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (name, categories) = value.split_once(':').unwrap_or((value, ""));
        if normalize_name(name) == "granular" {
            let mut policy = GranularApprovalPolicy::default();
            if !categories.trim().is_empty() {
                for category in categories.split(',') {
                    match normalize_name(category).as_str() {
                        "sandbox-approval" => policy.sandbox_approval = true,
                        "rules" => policy.rules = true,
                        "project-mcp" => policy.project_mcp = true,
                        "project-agents" => policy.project_agents = true,
                        _ => {
                            return Err(format!(
                                "unknown granular approval category {category:?}; expected sandbox-approval, rules, project-mcp, or project-agents"
                            ));
                        }
                    }
                }
            }
            return Ok(Self::Granular(policy));
        }
        match normalize_name(value).as_str() {
            "on-request" | "onrequest" => Ok(Self::OnRequest),
            "untrusted" => Ok(Self::UnlessTrusted),
            "never" => Ok(Self::Never),
            _ => Err(format!(
                "unknown approval policy {value:?}; expected on-request, untrusted, never, or granular[:CATEGORY,...]"
            )),
        }
    }
}

impl From<crate::protocol::ApprovalPolicy> for ApprovalPolicy {
    fn from(value: crate::protocol::ApprovalPolicy) -> Self {
        match value {
            crate::protocol::ApprovalPolicy::OnRequest => Self::OnRequest,
            crate::protocol::ApprovalPolicy::UnlessTrusted => Self::UnlessTrusted,
            crate::protocol::ApprovalPolicy::Granular(policy) => Self::Granular(policy),
            crate::protocol::ApprovalPolicy::Never => Self::Never,
        }
    }
}

impl From<ApprovalPolicy> for crate::protocol::ApprovalPolicy {
    fn from(value: ApprovalPolicy) -> Self {
        match value {
            ApprovalPolicy::OnRequest => Self::OnRequest,
            ApprovalPolicy::UnlessTrusted => Self::UnlessTrusted,
            ApprovalPolicy::Granular(policy) => Self::Granular(policy),
            ApprovalPolicy::Never => Self::Never,
        }
    }
}

/// Permission bundles users select from the CLI, settings, or TUI.
///
/// Plan mode is not a preset; it is separate [`PlanState`] that temporarily
/// forces the [`PermissionPreset::ReadOnly`] preset.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionPreset {
    /// Confine writes to the workspace and ask before anything unconfined.
    AskForApproval,
    /// Confine writes to the workspace and route unconfined calls through automatic review.
    ApproveForMe,
    /// Run without confinement or approval.
    FullAccess,
    /// Allow inspection only.
    ReadOnly,
    /// Axes chosen individually; not a bundle the pickers offer.
    Custom,
}

impl PermissionPreset {
    /// Every preset, in the order a picker should list them.
    pub const ALL: [Self; 4] = [
        Self::AskForApproval,
        Self::ApproveForMe,
        Self::FullAccess,
        Self::ReadOnly,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::AskForApproval => "ask-for-approval",
            Self::ApproveForMe => "approve-for-me",
            Self::FullAccess => "full-access",
            Self::ReadOnly => "read-only",
            Self::Custom => "custom",
        }
    }

    /// The sandbox this preset asks the caller to enforce.
    pub fn sandbox_mode(self) -> SandboxMode {
        self.axes().sandbox_mode
    }

    /// The axes this preset expands into.
    ///
    /// [`Self::Custom`] carries no bundle of its own; callers that hold only a
    /// label get the conservative workspace-write defaults.
    pub fn axes(self) -> PermissionAxes {
        match self {
            Self::AskForApproval => {
                PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::OnRequest)
            }
            Self::ApproveForMe => PermissionAxes {
                sandbox_mode: SandboxMode::WorkspaceWrite,
                approval: ApprovalPolicy::OnRequest,
                auto_review: true,
            },
            Self::FullAccess => {
                PermissionAxes::new(SandboxMode::DangerFullAccess, ApprovalPolicy::Never)
            }
            Self::ReadOnly => PermissionAxes::new(SandboxMode::ReadOnly, ApprovalPolicy::OnRequest),
            Self::Custom => {
                PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::OnRequest)
            }
        }
    }
}

/// One session's independent permission axes.
///
/// The sandbox mode and the approval policy are not coupled: every combination
/// is meaningful, including a workspace-write sandbox that never asks and is
/// therefore unable to run anything outside the workspace.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionAxes {
    pub sandbox_mode: SandboxMode,
    pub approval: ApprovalPolicy,
    /// Route calls that leave the confinement to the automatic reviewer before
    /// falling back to the human approval prompt.
    #[serde(default)]
    pub auto_review: bool,
}

impl PermissionAxes {
    pub fn new(sandbox_mode: SandboxMode, approval: ApprovalPolicy) -> Self {
        Self {
            sandbox_mode,
            approval,
            auto_review: false,
        }
    }

    /// Restrict writable sandbox sessions when the host cannot confine shell commands.
    pub(crate) fn for_host(self) -> Self {
        if !crate::runtime::sandbox::MACOS_SANDBOX_DISABLED
            || self.sandbox_mode != SandboxMode::WorkspaceWrite
        {
            return self;
        }
        Self {
            sandbox_mode: SandboxMode::ReadOnly,
            ..self
        }
    }

    /// The preset whose axes match these exactly, if any.
    pub fn matching_preset(self) -> PermissionPreset {
        for preset in PermissionPreset::ALL {
            let axes = preset.axes();
            if axes.sandbox_mode == self.sandbox_mode
                && axes.approval == self.approval
                && axes.auto_review == self.auto_review
            {
                return preset;
            }
        }
        PermissionPreset::Custom
    }
}

impl fmt::Display for PermissionPreset {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for PermissionPreset {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match normalize_name(value).as_str() {
            "ask-for-approval" | "askforapproval" => Ok(Self::AskForApproval),
            "approve-for-me" | "approveforme" => Ok(Self::ApproveForMe),
            "full-access" | "fullaccess" => Ok(Self::FullAccess),
            "read-only" | "readonly" => Ok(Self::ReadOnly),
            "custom" => Ok(Self::Custom),
            _ => Err(format!(
                "unknown permission preset {value:?}; expected ask-for-approval, approve-for-me, full-access, read-only, or custom"
            )),
        }
    }
}

/// What a tool call is able to change.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolCapability {
    /// Inspection only.
    ReadOnly,
    /// Session bookkeeping such as goals and TODOs.
    State,
    /// Workspace file mutation.
    FileWrite,
    /// Arbitrary command execution.
    Shell,
    /// Subagent invocation or control.
    Subagent,
    /// MCP server tool.
    Mcp,
    /// Access governed by a separately authorized desktop lease.
    Desktop,
    /// Anything unclassified; treated as the most dangerous capability.
    Other,
}

/// Classify a tool call. Unknown tools fail closed as [`ToolCapability::Other`].
pub fn classify_tool(name: &str, input: &Value) -> ToolCapability {
    let name = name.trim().to_ascii_lowercase();
    match name.as_str() {
        "read"
        | "grep"
        | "find"
        | "ls"
        | crate::runtime::tools::SESSION_SEARCH_TOOL_NAME
        | crate::runtime::action_review::TOOL_NAME
        | "ask"
        | "lsp"
        | "lsp_diagnostics"
        | "history"
        | "list_mcp_resources"
        | "list_mcp_resource_templates"
        | "read_mcp_resource" => ToolCapability::ReadOnly,
        "goal" | "todo" | "exit_plan_mode" | crate::runtime::html_preview::TOOL_NAME => {
            ToolCapability::State
        }
        "workflow_directory" if input_action(input) == Some("read") => ToolCapability::ReadOnly,
        "write" | "edit" | "workflow_directory" => ToolCapability::FileWrite,
        "bash" => ToolCapability::Shell,
        "write_stdin" => {
            if input.is_object()
                && matches!(input.get("chars"), None | Some(Value::String(_)))
                && input
                    .get("chars")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .is_empty()
                && matches!(input.get("terminate"), None | Some(Value::Bool(false)))
            {
                ToolCapability::ReadOnly
            } else {
                ToolCapability::Shell
            }
        }
        "web_fetch" | "web_search" => ToolCapability::ReadOnly,
        "computer_use" => match input_action(input) {
            Some("status" | "close") => ToolCapability::State,
            _ => ToolCapability::Desktop,
        },
        "process" => match input_action(input) {
            Some("read" | "status") => ToolCapability::ReadOnly,
            _ => ToolCapability::Shell,
        },
        "send_message" if input.get("session").is_some() => ToolCapability::FileWrite,
        "send_message" => ToolCapability::State,
        "agent" | "task_stop" | "workflow" => ToolCapability::Subagent,
        "task_list" | "task_get" | "list_agents" | "agent_workspaces" | "team_session_list"
        | "team_task_list" => ToolCapability::ReadOnly,
        "team_task_create" | "team_task_update" | "team_task_claim" => ToolCapability::FileWrite,
        "subagent" => match input_action(input) {
            Some("list" | "workspaces" | "status" | "wait" | "result") => ToolCapability::ReadOnly,
            _ => ToolCapability::Subagent,
        },
        crate::runtime::tools::host_coordination::TOOL_NAME => {
            match input.get("operation").and_then(Value::as_str) {
                Some("discover" | "select" | "status") => ToolCapability::ReadOnly,
                _ => ToolCapability::Subagent,
            }
        }
        _ if name.starts_with("mcp__") => ToolCapability::Mcp,
        _ => ToolCapability::Other,
    }
}

fn input_action(input: &Value) -> Option<&str> {
    input.get("action").and_then(Value::as_str)
}

/// Where the caller reports a call will run.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Boundary {
    /// Confined by the sandbox the [`SandboxMode`] describes.
    InsideSandbox,
    /// Outside that sandbox; only an approval or a full-access policy can allow it.
    OutsideSandbox,
    /// A path that policy never lets a tool touch (for example `.git` or `.env`).
    ProtectedPath,
    /// The sandbox could not be established, so nothing is confined.
    SandboxUnavailable,
}

/// One tool call presented to [`decide`].
#[derive(Clone, Copy, Debug)]
pub struct PermissionCall<'a> {
    pub name: &'a str,
    pub input: &'a Value,
}

impl<'a> PermissionCall<'a> {
    pub fn new(name: &'a str, input: &'a Value) -> Self {
        Self { name, input }
    }

    fn command(&self) -> Option<&'a str> {
        self.input.get("command").and_then(Value::as_str)
    }

    fn stdin_chars(&self) -> Option<&'a str> {
        self.input
            .get("chars")
            .and_then(Value::as_str)
            .filter(|chars| !chars.is_empty())
    }

    fn path(&self) -> Option<&'a str> {
        self.input.get("path").and_then(Value::as_str)
    }

    /// Split `mcp__<server>__<tool>` back into its parts.
    fn mcp_parts(&self) -> Option<(String, String)> {
        let name = self.name.to_ascii_lowercase();
        let rest = name.strip_prefix("mcp__")?;
        let (server, tool) = rest.split_once("__")?;
        Some((server.to_owned(), tool.to_owned()))
    }
}

/// Match rules against exactly the trimmed query that web_search transmits.
pub(crate) fn web_search_query(input: &Value) -> Option<&str> {
    input
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|query| !query.is_empty())
}

/// The action a configured rule assigns to a call.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleAction {
    Deny,
    Ask,
    Allow,
}

/// The outcome [`decide`] chooses for one tool call.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DecisionAction {
    /// Run without asking anyone.
    Allow,
    /// Ask the user for approval.
    Ask,
    /// Send the call to an [`AutoReviewer`] before deciding.
    Review,
    /// Refuse outright.
    Deny,
}

/// Effective permission for one tool call plus an explanation for prompts and logs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Decision {
    pub action: DecisionAction,
    pub reason: String,
}

impl Decision {
    pub fn allow(reason: impl Into<String>) -> Self {
        Self {
            action: DecisionAction::Allow,
            reason: reason.into(),
        }
    }

    pub fn ask(reason: impl Into<String>) -> Self {
        Self {
            action: DecisionAction::Ask,
            reason: reason.into(),
        }
    }

    pub fn review(reason: impl Into<String>) -> Self {
        Self {
            action: DecisionAction::Review,
            reason: reason.into(),
        }
    }

    pub fn deny(reason: impl Into<String>) -> Self {
        Self {
            action: DecisionAction::Deny,
            reason: reason.into(),
        }
    }

    pub fn is_allowed(&self) -> bool {
        self.action == DecisionAction::Allow
    }
}

/// A single configured permission rule.
#[derive(Clone, Debug)]
pub enum RuleMatcher {
    /// A whole tool: `read`, `webfetch`.
    Tool(String),
    /// A tokenized command prefix: `Bash(git status:*)`.
    BashPrefix(Vec<String>),
    /// The legacy command-start rule `ProcessStart(cargo test:*)`.
    ProcessStartPrefix(Vec<String>),
    /// A workspace-relative path pattern for a file tool: `Write(src/**)`.
    Path {
        /// Lowercase file tool name (`read`, `write`, or `edit`).
        tool: String,
        pattern: String,
        glob: GlobMatcher,
    },
    /// A case-insensitive glob for externally submitted search queries.
    WebSearchQuery {
        pattern: String,
        matcher: regex::bytes::Regex,
    },
    /// An MCP server tool: `Mcp(github/create_issue)`.
    Mcp { server: String, tool: String },
}

impl RuleMatcher {
    /// Parse one rule string.
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        ensure!(!text.is_empty(), "permission rule is empty");
        let Some(open) = text.find('(') else {
            ensure!(
                !text.chars().any(char::is_whitespace),
                "permission rule {text:?} must be a tool name or a tool rule"
            );
            let tool = if text.eq_ignore_ascii_case("websearch") {
                "web_search".to_owned()
            } else {
                text.to_ascii_lowercase()
            };
            return Ok(Self::Tool(tool));
        };
        ensure!(
            text.ends_with(')'),
            "permission rule {text:?} is missing a closing `)`"
        );
        let tool = text[..open].trim();
        let argument = text[open + 1..text.len() - 1].trim();
        ensure!(
            !tool.is_empty() && !tool.chars().any(char::is_whitespace),
            "permission rule {text:?} is missing a tool name"
        );
        ensure!(
            !argument.is_empty(),
            "permission rule {text:?} is missing an argument"
        );
        match tool.to_ascii_lowercase().as_str() {
            "bash" => parse_exec_prefix(argument)
                .map(Self::BashPrefix)
                .with_context(|| format!("permission rule {text:?}")),
            "processstart" => parse_exec_prefix(argument)
                .map(Self::ProcessStartPrefix)
                .with_context(|| format!("permission rule {text:?}")),
            "read" | "write" | "edit" => {
                parse_path_rule(&tool.to_ascii_lowercase(), argument, text)
            }
            "websearch" | "web_search" => {
                let glob = GlobBuilder::new(argument)
                    .case_insensitive(true)
                    .backslash_escape(true)
                    .build()
                    .with_context(|| {
                        format!("permission rule {text:?} has an invalid query glob")
                    })?;
                // Match the raw query, not a path with platform-specific separators.
                let matcher = regex::bytes::RegexBuilder::new(glob.regex())
                    .dot_matches_new_line(true)
                    .build()
                    .with_context(|| {
                        format!("permission rule {text:?} has an invalid query glob")
                    })?;
                Ok(Self::WebSearchQuery {
                    pattern: argument.to_owned(),
                    matcher,
                })
            }
            "mcp" => parse_mcp_rule(argument).with_context(|| format!("permission rule {text:?}")),
            _ => bail!(
                "permission rule {text:?} names unsupported tool {tool:?}; expected Bash, ProcessStart, Read, Write, Edit, WebSearch, or Mcp"
            ),
        }
    }

    /// Whether this matcher selects `call` when evaluated as `action`.
    ///
    /// An execution prefix can authorize a literal command. A deny or ask
    /// rule can also select a segment of a compound command.
    pub fn matches(&self, call: &PermissionCall<'_>, action: RuleAction) -> bool {
        match self {
            Self::Tool(tool) => {
                let canonical = crate::protocol::browser_use::canonical_tool_name;
                canonical(call.name).eq_ignore_ascii_case(canonical(tool))
                    || (tool == "process"
                        && (call.name.eq_ignore_ascii_case("bash")
                            || call.name.eq_ignore_ascii_case("write_stdin")))
            }
            Self::BashPrefix(prefix) => {
                (call.name.eq_ignore_ascii_case("bash")
                    && call
                        .command()
                        .is_some_and(|command| exec_prefix_matches(prefix, command, action)))
                    || (call.name.eq_ignore_ascii_case("write_stdin")
                        && matches!(action, RuleAction::Deny | RuleAction::Ask)
                        && call
                            .stdin_chars()
                            .is_some_and(|chars| exec_prefix_matches(prefix, chars, action)))
            }
            Self::ProcessStartPrefix(prefix) => {
                (call.name.eq_ignore_ascii_case("bash")
                    || (call.name.eq_ignore_ascii_case("process")
                        && input_action(call.input) == Some("start")))
                    && call
                        .command()
                        .is_some_and(|command| exec_prefix_matches(prefix, command, action))
            }
            Self::Path { tool, glob, .. } => {
                call.name.eq_ignore_ascii_case(tool)
                    && call
                        .path()
                        .and_then(normalize_rule_path)
                        .is_some_and(|path| glob.is_match(&path))
            }
            Self::WebSearchQuery { matcher, .. } => {
                call.name.eq_ignore_ascii_case("web_search")
                    && web_search_query(call.input)
                        .is_some_and(|query| matcher.is_match(query.as_bytes()))
            }
            Self::Mcp { server, tool } => {
                call.mcp_parts().is_some_and(|(call_server, call_tool)| {
                    call_server == *server && call_tool == *tool
                })
            }
        }
    }
}

impl fmt::Display for RuleMatcher {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tool(tool) => formatter.write_str(tool),
            Self::BashPrefix(prefix) => write!(formatter, "Bash({}:*)", prefix.join(" ")),
            Self::ProcessStartPrefix(prefix) => {
                write!(formatter, "ProcessStart({}:*)", prefix.join(" "))
            }
            Self::Path { tool, pattern, .. } => {
                write!(formatter, "{}({pattern})", title_case_tool(tool))
            }
            Self::WebSearchQuery { pattern, .. } => write!(formatter, "WebSearch({pattern})"),
            Self::Mcp { server, tool } => write!(formatter, "Mcp({server}/{tool})"),
        }
    }
}

fn title_case_tool(tool: &str) -> String {
    let mut characters = tool.chars();
    match characters.next() {
        Some(first) => first.to_ascii_uppercase().to_string() + characters.as_str(),
        None => String::new(),
    }
}

fn parse_exec_prefix(argument: &str) -> Result<Vec<String>> {
    let prefix = argument.strip_suffix(":*").unwrap_or(argument).trim();
    ensure!(!prefix.is_empty(), "execution rule needs a command prefix");
    ensure!(
        !prefix.contains("$(")
            && !prefix
                .chars()
                .any(|character| SHELL_BOUNDARY_CHARACTERS.contains(&character)),
        "execution rule prefix {prefix:?} cannot contain shell operators"
    );
    Ok(prefix.split_whitespace().map(str::to_owned).collect())
}

fn parse_path_rule(tool: &str, argument: &str, text: &str) -> Result<RuleMatcher> {
    // Call paths lose one leading `@` before matching, so a rule authored in
    // the same form (`Write(@src/**)`) keeps selecting the same files.
    let argument = argument.strip_prefix('@').unwrap_or(argument);
    ensure!(
        !argument.contains(".."),
        "permission rule {text:?} cannot contain `..`"
    );
    let glob = GlobBuilder::new(argument)
        .literal_separator(true)
        .build()
        .with_context(|| format!("permission rule {text:?} has an invalid glob"))?
        .compile_matcher();
    Ok(RuleMatcher::Path {
        tool: tool.to_owned(),
        pattern: argument.to_owned(),
        glob,
    })
}

fn parse_mcp_rule(argument: &str) -> Result<RuleMatcher> {
    let (server, tool) = argument
        .split_once('/')
        .with_context(|| format!("MCP rule {argument:?} must be `Mcp(server/tool)`"))?;
    ensure!(
        !server.trim().is_empty() && !tool.trim().is_empty() && !tool.contains('/'),
        "MCP rule {argument:?} must be `Mcp(server/tool)`"
    );
    Ok(RuleMatcher::Mcp {
        server: sanitize_mcp_part(server),
        tool: sanitize_mcp_part(tool),
    })
}

/// MCP tool names are `mcp__<server>__<tool>` with every other character
/// replaced by `_` (`crate::runtime::mcp` builds them this way), so rule parts are
/// sanitized the same way and compared case-insensitively.
fn sanitize_mcp_part(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' {
                character.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

fn bash_is_compound(command: &str) -> bool {
    command.contains("$(")
        || command
            .chars()
            .any(|character| SHELL_BOUNDARY_CHARACTERS.contains(&character))
}

fn bash_tokens(segment: &str) -> Vec<&str> {
    segment.split_whitespace().collect()
}

/// An approval can cover a command prefix only when the whole command uses
/// literal words. Keep shell syntax, expansions and launchers on exact approval.
pub(crate) fn literal_exec_words(command: &str) -> Option<Vec<&str>> {
    let words = command.split_ascii_whitespace().collect::<Vec<_>>();
    let executable = words.first()?.to_ascii_lowercase();
    let executable = executable.strip_suffix(".exe").unwrap_or(&executable);
    if !executable
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphabetic)
        || executable.contains('/')
        || matches!(
            executable,
            "bash"
                | "sh"
                | "zsh"
                | "fish"
                | "dash"
                | "ksh"
                | "cmd"
                | "powershell"
                | "pwsh"
                | "env"
                | "sudo"
                | "doas"
                | "runas"
                | "wsl"
                | "ssh"
                | "xargs"
                | "find"
                | "exec"
                | "eval"
                | "source"
                | "command"
                | "nohup"
                | "timeout"
                | "busybox"
                | "nice"
                | "taskset"
                | "node"
                | "deno"
                | "bun"
                | "perl"
                | "ruby"
        )
        || executable.starts_with("python")
        || bash_is_compound(command)
        || command.bytes().any(|byte| {
            byte != b' '
                && byte != b'\t'
                && !byte.is_ascii_alphanumeric()
                && !b"._-/:,".contains(&byte)
        })
    {
        return None;
    }
    Some(words)
}

fn tokens_match(tokens: &[&str], prefix: &[String]) -> bool {
    tokens.len() >= prefix.len()
        && prefix
            .iter()
            .zip(tokens)
            .all(|(expected, token)| expected == token)
}

fn exec_prefix_matches(prefix: &[String], command: &str, action: RuleAction) -> bool {
    match action {
        RuleAction::Allow => {
            literal_exec_words(command).is_some_and(|words| tokens_match(&words, prefix))
        }
        RuleAction::Deny | RuleAction::Ask => bash_segment_matches(prefix, command),
    }
}

/// Deny and ask rules also cover any simple command inside a compound command,
/// so `ls; rm -rf ~`, `FOO=1 /bin/rm -rf ~`, and `write_stdin` lines still
/// match `Bash(rm:*)`.
fn bash_segment_matches(prefix: &[String], command: &str) -> bool {
    command
        .split(|character| character == '\r' || SHELL_BOUNDARY_CHARACTERS.contains(&character))
        .any(|segment| {
            let tokens = bash_tokens(segment);
            !tokens.is_empty() && deny_ask_tokens_match(&tokens, prefix)
        })
}

fn is_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn strip_simple_quotes(token: &str) -> &str {
    let token = token
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .or_else(|| {
            token
                .strip_prefix('\'')
                .and_then(|rest| rest.strip_suffix('\''))
        })
        .unwrap_or(token);
    token.strip_prefix('\\').unwrap_or(token)
}

fn command_token_matches(token: &str, expected: &str) -> bool {
    if token == expected {
        return true;
    }
    let unquoted = strip_simple_quotes(token);
    if unquoted == expected {
        return true;
    }
    if expected.contains('/') || expected.contains('\\') {
        return false;
    }
    let basename = unquoted.rsplit(['/', '\\']).next().unwrap_or(unquoted);
    let basename = basename.strip_suffix(".exe").unwrap_or(basename);
    let expected = expected.strip_suffix(".exe").unwrap_or(expected);
    basename == expected
}

fn deny_ask_tokens_match(tokens: &[&str], prefix: &[String]) -> bool {
    if tokens.is_empty() || prefix.is_empty() {
        return false;
    }
    let matches_at = |slice: &[&str]| -> bool {
        slice.len() >= prefix.len()
            && command_token_matches(slice[0], &prefix[0])
            && prefix[1..]
                .iter()
                .zip(&slice[1..])
                .all(|(expected, token)| strip_simple_quotes(token) == expected.as_str())
    };
    if matches_at(tokens) {
        return true;
    }
    let mut index = 0;
    while index < tokens.len() {
        if is_env_assignment(tokens[index]) {
            index += 1;
            continue;
        }
        let command = strip_simple_quotes(tokens[index]);
        let base = command.rsplit(['/', '\\']).next().unwrap_or(command);
        if matches!(base, "env" | "command" | "exec") {
            index += 1;
            while index < tokens.len() {
                if tokens[index] == "--" {
                    index += 1;
                    break;
                }
                if tokens[index] == "-u" && base == "env" {
                    index = (index + 2).min(tokens.len());
                    continue;
                }
                if tokens[index].starts_with('-') {
                    index += 1;
                    continue;
                }
                break;
            }
            continue;
        }
        break;
    }
    index < tokens.len() && matches_at(&tokens[index..])
}

/// Normalize a workspace-relative path for glob matching. Absolute paths and
/// paths containing `..` return `None`, so they never match a path rule.
fn normalize_rule_path(raw: &str) -> Option<String> {
    if raw.trim().is_empty() {
        return None;
    }
    // The file layer strips one leading `@` before resolving, so a rule for
    // `src/**` must also select `@src/main.rs`.
    let raw = raw.trim();
    let raw = raw.strip_prefix('@').unwrap_or(raw);
    let mut parts = Vec::new();
    for component in Path::new(raw).components() {
        match component {
            Component::Normal(value) => parts.push(value.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Paths policy protects even when a rule names them.
pub fn is_protected_path(path: &Path) -> bool {
    // The file layer strips one leading `@` before resolving, so the policy
    // must judge the same path the file layer will open.
    let text = path.to_string_lossy();
    let text = text.strip_prefix('@').unwrap_or(&text);
    let components = Path::new(text)
        .components()
        .filter_map(|component| match component {
            Component::Normal(value) => Some(value.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect::<Vec<_>>();
    components.iter().any(|component| component == ".git")
        || components
            .last()
            .is_some_and(|component| component == ".env")
}

/// Configured rules, split by the action they assign.
///
/// A call is matched against deny rules first, then ask rules, then allow rules,
/// so deny always wins.
#[derive(Clone, Debug, Default)]
pub struct PermissionRules {
    allow: Vec<RuleMatcher>,
    ask: Vec<RuleMatcher>,
    deny: Vec<RuleMatcher>,
}

impl PermissionRules {
    pub fn empty() -> Self {
        Self::default()
    }

    /// Parse `{"allow": [...], "ask": [...], "deny": [...]}`.
    pub fn from_json(text: &str) -> Result<Self> {
        let value: Value =
            serde_json::from_str(text).context("parse permission rules JSON document")?;
        Self::from_value(&value)
    }

    pub fn from_value(value: &Value) -> Result<Self> {
        let object = value
            .as_object()
            .context("permission rules must be a JSON object")?;
        let mut rules = Self::empty();
        for (key, entries) in object {
            let target = rule_list_mut(&mut rules, key)?;
            let entries = entries
                .as_array()
                .with_context(|| format!("permission rule list {key:?} must be an array"))?;
            for entry in entries {
                let text = entry
                    .as_str()
                    .with_context(|| format!("permission rule in {key:?} must be a string"))?;
                let matcher =
                    RuleMatcher::parse(text).with_context(|| format!("invalid rule in {key:?}"))?;
                target.push(matcher);
            }
        }
        Ok(rules)
    }

    /// Load the user rule file. A missing file means no rules.
    pub fn load_user() -> Result<Self> {
        match user_rules_path() {
            Some(path) => read_rules_file(&path),
            None => Ok(Self::empty()),
        }
    }

    /// Load the user rule file and overlay `<project>/.vanora/permissions.json`.
    ///
    /// The project layer may only add deny and ask rules, so a checked-out
    /// repository cannot widen its own permissions.
    pub fn load_project(project_dir: &Path) -> Result<Self> {
        let project_path = project_dir.join(".vanora").join("permissions.json");
        let project = read_rules_file(&project_path)?;
        load_layers(user_rules_path().as_deref(), &project)
    }

    /// Add project-level deny and ask rules to these rules.
    pub fn extend_project(&mut self, project: &PermissionRules) -> Result<()> {
        ensure!(
            project.allow.is_empty(),
            "project permission rules cannot grant allow rules; move them to the user permission file"
        );
        self.ask.extend(project.ask.iter().cloned());
        self.deny.extend(project.deny.iter().cloned());
        Ok(())
    }

    pub fn allow_rules(&self) -> &[RuleMatcher] {
        &self.allow
    }

    pub fn ask_rules(&self) -> &[RuleMatcher] {
        &self.ask
    }

    pub fn deny_rules(&self) -> &[RuleMatcher] {
        &self.deny
    }

    pub fn is_empty(&self) -> bool {
        self.allow.is_empty() && self.ask.is_empty() && self.deny.is_empty()
    }

    /// First deny rule matching `call`.
    pub fn deny_match(&self, call: &PermissionCall<'_>) -> Option<&RuleMatcher> {
        first_match(&self.deny, call, RuleAction::Deny)
    }

    /// First ask rule matching `call`.
    pub fn ask_match(&self, call: &PermissionCall<'_>) -> Option<&RuleMatcher> {
        first_match(&self.ask, call, RuleAction::Ask)
    }

    /// First allow rule matching `call`.
    pub fn allow_match(&self, call: &PermissionCall<'_>) -> Option<&RuleMatcher> {
        first_match(&self.allow, call, RuleAction::Allow)
    }
}

fn first_match<'a>(
    rules: &'a [RuleMatcher],
    call: &PermissionCall<'_>,
    action: RuleAction,
) -> Option<&'a RuleMatcher> {
    rules.iter().find(|rule| rule.matches(call, action))
}

fn rule_list_mut<'a>(
    rules: &'a mut PermissionRules,
    key: &str,
) -> Result<&'a mut Vec<RuleMatcher>> {
    Ok(match key {
        "allow" => &mut rules.allow,
        "ask" => &mut rules.ask,
        "deny" => &mut rules.deny,
        other => bail!("unknown permission rule list {other:?}; expected allow, ask, or deny"),
    })
}

fn load_layers(user_path: Option<&Path>, project: &PermissionRules) -> Result<PermissionRules> {
    let mut rules = match user_path {
        Some(path) => read_rules_file(path)?,
        None => PermissionRules::empty(),
    };
    rules.extend_project(project)?;
    Ok(rules)
}

fn read_rules_file(path: &Path) -> Result<PermissionRules> {
    match fs::read_to_string(path) {
        Ok(text) => PermissionRules::from_json(&text)
            .with_context(|| format!("load permission rules {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(PermissionRules::empty()),
        Err(error) => {
            Err(error).with_context(|| format!("read permission rules {}", path.display()))
        }
    }
}

/// User rule file path, matching where the other Vanora configs live.
pub fn user_rules_path() -> Option<PathBuf> {
    if let Some(agent_dir) = crate::runtime::explicit_agent_dir() {
        return Some(agent_dir.join("permissions.json"));
    }
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|home| !home.is_empty())
        .map(|home| PathBuf::from(home).join(".vanora").join("permissions.json"))
}

/// Plan-mode bookkeeping for one session.
///
/// Entering plan mode records the sandbox mode and forces [`SandboxMode::ReadOnly`];
/// leaving plan mode restores that mode. The approval policy is unchanged.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PlanState {
    active: bool,
    plan: Option<String>,
    previous_sandbox_mode: Option<SandboxMode>,
}

impl PlanState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn plan(&self) -> Option<&str> {
        self.plan.as_deref()
    }

    pub fn previous_sandbox_mode(&self) -> Option<SandboxMode> {
        self.previous_sandbox_mode
    }

    /// Record the sandbox mode to restore for an active plan that has none.
    ///
    /// Sessions saved before plan mode kept the sandbox mode carry the preset
    /// label instead, so a restored plan deserializes active with no mode to
    /// restore. Resume re-applies the plan over the stored axes; adopting that
    /// mode keeps `leave_plan` from dropping the session back to read-only.
    pub fn adopt(&mut self, sandbox_mode: SandboxMode) {
        if self.active && self.previous_sandbox_mode.is_none() {
            self.previous_sandbox_mode = Some(sandbox_mode);
        }
    }

    /// Enter plan mode with no plan text yet, remembering the sandbox mode to
    /// restore later. The submitted plan arrives through [`Self::set_plan`].
    pub fn activate(&mut self, sandbox_mode: &mut SandboxMode) {
        if !self.active {
            self.previous_sandbox_mode = Some(*sandbox_mode);
            self.plan = None;
            self.active = true;
        }
        *sandbox_mode = SandboxMode::ReadOnly;
    }

    /// Record the plan text for the active plan.
    pub fn set_plan(&mut self, plan: impl Into<String>) {
        if self.active {
            self.plan = Some(plan.into());
        }
    }

    /// Leave plan mode and restore the sandbox mode that was active before.
    pub fn deactivate(&mut self, sandbox_mode: &mut SandboxMode) {
        if let Some(previous) = self.previous_sandbox_mode.take() {
            *sandbox_mode = previous;
        }
        self.active = false;
        self.plan = None;
    }
}

/// Session inputs to [`decide`].
#[derive(Clone, Copy, Debug)]
pub struct PermissionContext<'a> {
    /// The axes in force for this call, after plan mode narrowed the mode.
    pub axes: PermissionAxes,
    pub boundary: Boundary,
    pub rules: &'a PermissionRules,
    /// Whether shell commands really run inside the OS sandbox.
    pub sandbox_active: bool,
    pub(crate) sandbox_refusal: Option<&'a str>,
    pub plan_active: bool,
    /// Whether multi-user privacy isolation hard-denies host secret paths.
    pub(crate) multi_user_privacy: bool,
}

/// Confinement recorded when an interactive shell session starts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ShellSessionConfinement {
    pub escalated: bool,
    pub sandbox_mode: SandboxMode,
}

/// Interactive shell session confinement shared across one session's snapshots.
#[derive(Clone, Debug, Default)]
pub(crate) struct ShellSessionTracker(
    std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, ShellSessionConfinement>>>,
);

impl ShellSessionTracker {
    pub(crate) fn record(&self, session_id: &str, record: ShellSessionConfinement) {
        let mut sessions = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if sessions.len() >= 256 && !sessions.contains_key(session_id) {
            sessions.clear();
        }
        sessions.insert(session_id.to_owned(), record);
    }

    pub(crate) fn get(&self, session_id: &str) -> Option<ShellSessionConfinement> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .copied()
    }
}

/// Everything the tool gate needs to know about one session's permissions.
///
/// `sandbox_active` reports whether commands are actually confined; the axes
/// alone are not evidence of a working sandbox.
#[derive(Clone, Debug)]
pub struct SessionPermissions {
    /// Bundle label matching [`Self::axes`], or [`PermissionPreset::Custom`]
    /// after an axis was set individually.
    pub preset: PermissionPreset,
    pub axes: PermissionAxes,
    pub plan: PlanState,
    pub rules: PermissionRules,
    pub sandbox_active: bool,
    /// Why shell execution is blocked rather than falling back to local execution.
    pub(crate) sandbox_refusal: Option<String>,
    /// Delegated tasks confine file tools to this checkout and require a shell sandbox.
    pub(crate) host_task_checkout: Option<PathBuf>,
    pub(crate) additional_workspace_roots: std::sync::Arc<[PathBuf]>,
    /// Permission snapshots captured by background work share this signal.
    pub(crate) approval_lifetime: CancellationToken,
    /// Search routing is shared by this session's permission snapshots only.
    pub(crate) web_search: crate::runtime::tools::SearchSession,
    /// Advisory review state shared with workers spawned by this session.
    pub(crate) action_review: crate::runtime::action_review::ActionReview,
    /// Confinement metadata for persistent `bash` sessions started in this session.
    pub(crate) shell_sessions: ShellSessionTracker,
    /// Multi-user privacy guardrails: hard-deny host secret files and prevent
    /// silent full-access execution by collaborators.
    pub(crate) multi_user_privacy: bool,
}

/// Filesystem reach derived from the effective sandbox mode and approval
/// policy.
///
/// Reads follow the sandbox's read view, which sees the host read-only. Writes
/// are limited to the workspace unless the session runs without a sandbox, or
/// the approval policy can grant an outside write at the moment it is asked
/// for.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FileAccess {
    pub read_outside: bool,
    pub write_outside: bool,
}

impl SessionPermissions {
    pub fn new(preset: PermissionPreset, rules: PermissionRules, sandbox_active: bool) -> Self {
        Self {
            preset,
            axes: preset.axes(),
            plan: PlanState::default(),
            rules,
            sandbox_active,
            sandbox_refusal: None,
            host_task_checkout: None,
            additional_workspace_roots: std::sync::Arc::default(),
            approval_lifetime: CancellationToken::new(),
            web_search: crate::runtime::tools::SearchSession::default(),
            action_review: Default::default(),
            shell_sessions: ShellSessionTracker::default(),
            multi_user_privacy: false,
        }
    }

    /// Build a session from axes chosen individually; the preset label follows
    /// from them.
    pub fn from_axes(axes: PermissionAxes, rules: PermissionRules, sandbox_active: bool) -> Self {
        Self {
            preset: axes.matching_preset(),
            axes,
            plan: PlanState::default(),
            rules,
            sandbox_active,
            sandbox_refusal: None,
            host_task_checkout: None,
            additional_workspace_roots: std::sync::Arc::default(),
            approval_lifetime: CancellationToken::new(),
            web_search: crate::runtime::tools::SearchSession::default(),
            action_review: Default::default(),
            shell_sessions: ShellSessionTracker::default(),
            multi_user_privacy: false,
        }
    }

    /// Return a copy hardened for multi-user collaboration: host secret files
    /// are hard-denied, and `danger-full-access` is tightened to workspace
    /// confinement with host-owner approval required for escalations.
    pub(crate) fn tightened_for_multi_user(&self, require_owner_approval: bool) -> Self {
        let mut tightened = self.clone();
        tightened.multi_user_privacy = true;
        if require_owner_approval && tightened.axes.sandbox_mode == SandboxMode::DangerFullAccess {
            let axes = PermissionAxes {
                sandbox_mode: SandboxMode::WorkspaceWrite,
                approval: ApprovalPolicy::OnRequest,
                auto_review: false,
            };
            tightened.set_axes(axes);
        }
        tightened
    }

    #[cfg(test)]
    pub(crate) fn record_shell_session(
        &self,
        session_id: &str,
        escalated: bool,
        sandbox_mode: SandboxMode,
    ) {
        self.shell_sessions.record(
            session_id,
            ShellSessionConfinement {
                escalated,
                sandbox_mode,
            },
        );
    }

    pub(crate) fn shell_session_confinement(
        &self,
        session_id: &str,
    ) -> Option<ShellSessionConfinement> {
        self.shell_sessions.get(session_id)
    }

    /// Start a new approval lifetime and retire snapshots of the previous one.
    pub(crate) fn revoke_session_grants(&mut self, grants: &mut HashSet<String>) {
        std::mem::take(&mut self.approval_lifetime).cancel();
        grants.clear();
    }

    /// Replace the axes and keep the bundle label truthful.
    pub fn set_axes(&mut self, axes: PermissionAxes) {
        self.axes = axes;
        self.preset = axes.matching_preset();
    }

    /// Enter plan mode: the sandbox narrows to read-only and the bundle label
    /// follows the narrowed axes.
    pub fn enter_plan(&mut self) {
        self.plan.activate(&mut self.axes.sandbox_mode);
        self.preset = self.axes.matching_preset();
    }

    /// Leave plan mode and restore the sandbox mode from before it.
    pub fn leave_plan(&mut self) {
        self.plan.deactivate(&mut self.axes.sandbox_mode);
        self.preset = self.axes.matching_preset();
    }

    pub(crate) fn leave_plan_on_host(&mut self) {
        self.leave_plan();
        self.set_axes(self.axes.for_host());
    }

    /// The sandbox the session should honor right now.
    ///
    /// An active plan always reports read-only, regardless of the mode it
    /// will restore later.
    pub fn effective_sandbox_mode(&self) -> SandboxMode {
        if self.plan.is_active() {
            SandboxMode::ReadOnly
        } else {
            self.axes.sandbox_mode
        }
    }

    /// The axes in force right now, with plan mode's read-only mode applied.
    pub fn effective_axes(&self) -> PermissionAxes {
        PermissionAxes {
            sandbox_mode: self.effective_sandbox_mode(),
            ..self.axes
        }
    }

    /// Filesystem reach implied by the effective mode and approval policy.
    pub fn file_access(&self) -> FileAccess {
        FileAccess {
            read_outside: self.host_task_checkout.is_none(),
            write_outside: self.host_task_checkout.is_none()
                && match self.effective_sandbox_mode() {
                    SandboxMode::DangerFullAccess => true,
                    SandboxMode::ReadOnly => false,
                    SandboxMode::WorkspaceWrite => self.axes.approval.asks_for_approval(),
                },
        }
    }

    /// Path resolution for tools that separately authorize every call before writing.
    pub(crate) fn tool_file_access(&self) -> FileAccess {
        let mut access = self.file_access();
        // Explicit ask rules can authorize a write even if the ordinary sandbox
        // approval route is disabled. Direct operations retain file_access().
        access.write_outside |= self.host_task_checkout.is_none()
            && self.effective_sandbox_mode() == SandboxMode::WorkspaceWrite
            && self
                .axes
                .approval
                .approval_denial(ApprovalKind::Rule)
                .is_none();
        access
    }

    /// Build a decision input from this session for one tool call.
    pub fn context<'a>(&'a self, boundary: Boundary) -> PermissionContext<'a> {
        let mut context = PermissionContext::new(self.effective_axes(), boundary, &self.rules)
            .with_sandbox_active(self.sandbox_active)
            .with_plan_active(self.plan.is_active());
        context.sandbox_refusal = self.sandbox_refusal.as_deref();
        context.multi_user_privacy = self.multi_user_privacy;
        context
    }
}

impl<'a> PermissionContext<'a> {
    pub fn new(axes: PermissionAxes, boundary: Boundary, rules: &'a PermissionRules) -> Self {
        Self {
            axes,
            boundary,
            rules,
            sandbox_active: false,
            sandbox_refusal: None,
            plan_active: false,
            multi_user_privacy: false,
        }
    }

    pub fn with_sandbox_active(mut self, sandbox_active: bool) -> Self {
        self.sandbox_active = sandbox_active;
        self
    }

    pub fn with_plan_active(mut self, plan_active: bool) -> Self {
        self.plan_active = plan_active;
        self
    }
}

/// Model-visible description of the permissions in force for one turn.
///
/// The rendering is driven by what [`decide`] will actually do, not by the
/// preset name alone: a session whose sandbox never came up must not tell the
/// model it is confined. Every fact here comes from the context, so a caller
/// that reports a different boundary gets a correspondingly different text.
pub fn render_permissions_instructions(context: &PermissionContext<'_>) -> String {
    let mode = context.axes.sandbox_mode;
    let approval = context.axes.approval;
    let mut text = String::new();
    if context.sandbox_refusal.is_some() {
        text.push_str("<permission_profile type=\"managed\">\n");
        text.push_str(&format!(
            "sandbox_mode is `{mode}` but the required sandbox is unavailable. Shell commands are refused, not run unconfined. The approval policy for other tools is `{approval}`.\n"
        ));
        text.push_str("</permission_profile>\n");
    } else if !context.sandbox_active {
        text.push_str("<permission_profile type=\"disabled\">\n");
        text.push_str(&format!(
            "sandbox_mode is `{mode}` but no sandbox confines this session's shell commands, so commands run unconfined. "
        ));
        text.push_str(&format!("The approval policy is `{approval}`. "));
        text.push_str(approval_sentence(approval, false));
        text.push('\n');
        text.push_str("</permission_profile>\n");
    } else {
        text.push_str("<permission_profile type=\"managed\">\n");
        text.push_str(&format!("sandbox_mode is `{mode}`. "));
        text.push_str(sandbox_mode_sentence(mode));
        text.push('\n');
        text.push_str(&format!("The approval policy is `{approval}`. "));
        text.push_str(approval_sentence(approval, true));
        text.push('\n');
        if context.boundary == Boundary::InsideSandbox && approval != ApprovalPolicy::UnlessTrusted
        {
            text.push_str(
                "Shell commands started by bash run inside this sandbox. write_stdin continues a bash session. Matching permission rules still apply.\n",
            );
        } else if context.boundary != Boundary::InsideSandbox {
            text.push_str(
                "This call leaves the sandbox, so it is subject to the approval policy above.\n",
            );
        }
        text.push_str("</permission_profile>\n");
    }
    text.push_str("\n# Escalation Requests\n\n");
    match (
        context.sandbox_refusal.is_some(),
        context.sandbox_active,
        approval.asks_for_approval(),
    ) {
        (true, _, _) => text.push_str(
            "Escalation is unavailable while shell execution is blocked. Use non-shell tools or ask the user to check the sandbox settings.\n",
        ),
        (false, true, true) => text.push_str(
            "To run one command outside the sandbox, set `sandboxPermissions` to `\"require_escalated\"` \
             and pass a non-empty `justification` explaining why the command must leave the sandbox. \
             Escalating without a justification is rejected. Do not escalate a command that works inside \
             the sandbox; continue with the sandboxed result instead.\n",
        ),
        (false, true, false) => text.push_str(
            "Sandbox approvals are disabled. Run commands inside the sandbox and do not pass `sandboxPermissions: \"require_escalated\"` to request an exception.\n",
        ),
        (false, false, true) => text.push_str(
            "There is no sandbox to escalate out of. Run the command directly; permission policy either \
             allows it or asks the user. Do not pass `sandboxPermissions: \"require_escalated\"` just to \
             get attention.\n",
        ),
        (false, false, false) => text.push_str(
            "There is no sandbox to escalate out of. Sandbox approvals are disabled.\n",
        ),
    }
    text.push_str(
        "\n`write` and `edit` are confined to the workspace. MCP, subagent, and CodeMode tools are not \
         sandboxed; permission rules govern them. `.git` and `.env` paths are denied regardless of the axes.\n",
    );
    text
}

fn approval_sentence(approval: ApprovalPolicy, sandbox_active: bool) -> &'static str {
    match (approval, sandbox_active) {
        (ApprovalPolicy::UnlessTrusted, _) => {
            "Shell commands require approval unless a trusted permission rule or a session grant matches. Other calls that leave their confinement require approval."
        }
        (ApprovalPolicy::OnRequest, true) => {
            "Calls that stay inside the sandbox run without asking; a call that needs to leave it asks for \
             approval, or goes to automatic review when automatic review is enabled."
        }
        (ApprovalPolicy::OnRequest, false) => {
            "A call that cannot run confined asks for approval, or goes to automatic review when automatic \
             review is enabled."
        }
        (ApprovalPolicy::Never, _) => {
            "Nothing asks for approval. A call that cannot run confined is refused."
        }
        (ApprovalPolicy::Granular(_), _) => {
            "Only the listed approval categories can ask for confirmation. Explicit ask rules take precedence over ordinary sandbox requests."
        }
    }
}

fn sandbox_mode_sentence(mode: SandboxMode) -> &'static str {
    match mode {
        SandboxMode::ReadOnly => {
            "The sandbox only permits reading files; commands that write are denied inside it."
        }
        SandboxMode::WorkspaceWrite => {
            "The sandbox permits reading files and writing inside the workspace; writes elsewhere are denied inside it."
        }
        SandboxMode::DangerFullAccess => "The sandbox does not restrict filesystem access.",
    }
}

/// One tool call offered to an [`AutoReviewer`].
#[derive(Clone, Debug)]
pub struct ReviewRequest {
    pub tool_name: String,
    pub input: Value,
    pub boundary: Boundary,
    pub axes: PermissionAxes,
}

impl ReviewRequest {
    pub fn new(call: &PermissionCall<'_>, boundary: Boundary, axes: PermissionAxes) -> Self {
        Self {
            tool_name: call.name.to_owned(),
            input: call.input.clone(),
            boundary,
            axes,
        }
    }
}

/// What an [`AutoReviewer`] decided for a call.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReviewDecision {
    Allow,
    Ask,
    Deny,
}

/// Future returned by [`AutoReviewer::review`].
pub type ReviewFuture<'a> = Pin<Box<dyn Future<Output = ReviewDecision> + Send + 'a>>;

/// Automatic reviewer for calls that [`decide`] sends to [`DecisionAction::Review`].
///
/// Classifier-backed implementations are wired by the frontend; the core
/// policy only exposes the seam.
pub trait AutoReviewer: Send + Sync {
    fn review<'a>(&'a self, request: &'a ReviewRequest) -> ReviewFuture<'a>;

    /// Drain usage reported by completed review requests since the last drain.
    fn take_usage(&self) -> Vec<crate::runtime::ProviderUsage> {
        Vec::new()
    }
}

/// Decide one call.
///
/// The checks run in this order:
///
/// 1. Protected paths and deny rules always win.
/// 2. A blocked executor refuses shell calls. Plan mode and read-only filesystem
///    deny calls outside their bounds.
/// 3. Ask rules use the rule approval category before the ordinary sandbox gate.
///    Project MCP trust still requires its own approval category.
/// 4. Untrusted mode asks for commands without a matching trusted rule.
///    Plan mode permits its other read-only and state operations.
/// 5. Read-only tools, state tools, and tools in full-access mode are allowed.
/// 6. Disabled approval categories block unconfined calls that require approval.
/// 7. Allow rules may authorize calls inside the remaining policy. The sandbox
///    boundary determines whether other calls are allowed, reviewed, or offered.
pub fn decide(call: &PermissionCall<'_>, context: &PermissionContext<'_>) -> Decision {
    decide_with_approval_kind(call, context, ApprovalKind::Sandbox)
}

pub(crate) fn decide_with_approval_kind(
    call: &PermissionCall<'_>,
    context: &PermissionContext<'_>,
    approval_kind: ApprovalKind,
) -> Decision {
    let capability = classify_tool(call.name, call.input);

    if context.boundary == Boundary::ProtectedPath {
        return Decision::deny("path is protected by permission policy");
    }
    if let Some(path) = call
        .path()
        .filter(|path| is_protected_path(Path::new(path)))
    {
        return Decision::deny(format!(
            "path {path:?} is protected by permission policy (.git or .env)"
        ));
    }
    if context.multi_user_privacy
        && let Some(path) = call
            .path()
            .filter(|path| crate::runtime::privacy::is_privacy_protected_path(Path::new(path)))
    {
        return Decision::deny(format!(
            "path {path:?} is blocked by multi-user privacy policy (host credentials or private keys)"
        ));
    }

    if let Some(rule) = context.rules.deny_match(call) {
        return Decision::deny(format!("denied by permission rule {rule}"));
    }
    if capability == ToolCapability::Shell
        && let Some(reason) = context.sandbox_refusal
    {
        return Decision::deny(reason);
    }

    let plan_allowance = if context.plan_active {
        match capability {
            ToolCapability::ReadOnly | ToolCapability::State => Some("read-only tool"),
            ToolCapability::Shell
                if context.sandbox_active && context.boundary == Boundary::InsideSandbox =>
            {
                Some("shell is confined by the read-only sandbox")
            }
            ToolCapability::Shell => {
                return Decision::deny("plan mode requires a read-only sandbox for shell commands");
            }
            ToolCapability::FileWrite
            | ToolCapability::Subagent
            | ToolCapability::Mcp
            | ToolCapability::Desktop
            | ToolCapability::Other => {
                return Decision::deny("plan mode only allows read-only tools");
            }
        }
    } else {
        None
    };

    if context.axes.sandbox_mode == SandboxMode::ReadOnly && capability == ToolCapability::FileWrite
    {
        return Decision::deny("the read-only sandbox denies file writes");
    }
    if context.axes.sandbox_mode == SandboxMode::ReadOnly
        && crate::protocol::browser_use::canonical_tool_name(call.name)
            == crate::protocol::browser_use::TOOL_NAME
    {
        return Decision::deny("the read-only session denies browser control");
    }
    if context.axes.sandbox_mode == SandboxMode::ReadOnly
        && capability == ToolCapability::Desktop
        && (matches!(input_action(call.input), Some("act" | "invoke"))
            || call.input["access"] == "control")
    {
        return Decision::deny("the read-only session denies desktop input");
    }
    if context.axes.sandbox_mode == SandboxMode::ReadOnly
        && call.name == crate::runtime::tools::host_coordination::TOOL_NAME
        && capability != ToolCapability::ReadOnly
    {
        return Decision::deny("the read-only session denies Host task delegation");
    }

    if let Some(rule) = context.rules.ask_match(call) {
        let reason = format!("permission rule {rule} requires approval");
        let approval = context.axes.approval;
        let denial = approval.approval_denial(ApprovalKind::Rule).or_else(|| {
            if approval_kind == ApprovalKind::ProjectMcp {
                approval.approval_denial(approval_kind)
            } else {
                None
            }
        });
        return match denial {
            Some(denial) => Decision::deny(format!("{reason} ({denial})")),
            None => Decision::ask(reason),
        };
    }

    if context.axes.approval == ApprovalPolicy::UnlessTrusted && capability == ToolCapability::Shell
    {
        return match context.rules.allow_match(call) {
            Some(rule) => Decision::allow(format!("allowed by trusted rule {rule}")),
            None => Decision::ask(
                "the untrusted approval policy requires confirmation for this shell command",
            ),
        };
    }

    if let Some(reason) = plan_allowance {
        return Decision::allow(reason);
    }

    if matches!(capability, ToolCapability::ReadOnly | ToolCapability::State) {
        return Decision::allow("read-only tool");
    }
    if capability == ToolCapability::Desktop {
        return Decision::allow("the desktop runtime checks the configured lease");
    }

    if context.axes.sandbox_mode == SandboxMode::DangerFullAccess {
        return Decision::allow("full access");
    }

    if context.boundary != Boundary::InsideSandbox
        && let Some(denial) = context.axes.approval.approval_denial(approval_kind)
    {
        return Decision::deny(format!(
            "{} ({denial})",
            unconfined_reason(context.boundary)
        ));
    }

    if let Some(rule) = context.rules.allow_match(call) {
        return Decision::allow(format!("allowed by permission rule {rule}"));
    }

    approval_decision(context)
}

fn unconfined_reason(boundary: Boundary) -> &'static str {
    match boundary {
        Boundary::SandboxUnavailable => {
            "no sandbox is available, so this call would run unconfined"
        }
        _ => "outside the session's confinement",
    }
}

/// Apply the approval policy to a call that did not stay inside the
/// confinement.
fn approval_decision(context: &PermissionContext<'_>) -> Decision {
    if context.boundary == Boundary::InsideSandbox {
        return Decision::allow("inside the session's confinement");
    }
    let reason = unconfined_reason(context.boundary);
    if context.axes.auto_review {
        Decision::review(reason)
    } else {
        Decision::ask(reason)
    }
}

/// Whether a language server may start. `call` describes the start (the
/// `lsp` tool with the server's id and command).
///
/// The `lsp` tools only read, but the server they start runs as the user,
/// outside the shell sandbox, and can run code from the workspace (build
/// scripts, procedural macros, a workspace-local TypeScript), which a
/// sandboxed command can write. So outside full access a start is a call
/// outside confinement: deny and ask rules apply, a policy that disables
/// sandbox approvals refuses it, and otherwise the user decides. Automatic
/// review is not offered, as for project MCP configuration: what a server
/// will run is not visible in the call.
pub(crate) fn decide_language_server_start(
    call: &PermissionCall<'_>,
    context: &PermissionContext<'_>,
) -> Decision {
    if let Some(rule) = context.rules.deny_match(call) {
        return Decision::deny(format!("denied by permission rule {rule}"));
    }
    if context.axes.sandbox_mode == SandboxMode::DangerFullAccess {
        return Decision::allow("full access");
    }
    if let Some(rule) = context.rules.ask_match(call) {
        let reason = format!("permission rule {rule} requires approval");
        return match context.axes.approval.approval_denial(ApprovalKind::Rule) {
            Some(denial) => Decision::deny(format!("{reason} ({denial})")),
            None => Decision::ask(reason),
        };
    }
    let reason = "a language server runs outside the session's confinement and can run code from the workspace";
    if let Some(denial) = context.axes.approval.approval_denial(ApprovalKind::Sandbox) {
        return Decision::deny(format!("{reason} ({denial})"));
    }
    if let Some(rule) = context.rules.allow_match(call) {
        return Decision::allow(format!("allowed by permission rule {rule}"));
    }
    Decision::ask(reason)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn granular_rules_take_precedence_over_sandbox_prompts() {
        let rules = rules(r#"{"ask":["Bash(echo guarded:*)"]}"#);
        let guarded = json!({"command": "echo guarded"});
        let ordinary = json!({"command": "echo ordinary"});
        let guarded = PermissionCall::new("bash", &guarded);
        let ordinary = PermissionCall::new("bash", &ordinary);

        let decide_with_policy = |flags: GranularApprovalPolicy, call: &PermissionCall<'_>| {
            let axes = PermissionAxes {
                approval: ApprovalPolicy::Granular(flags),
                sandbox_mode: SandboxMode::WorkspaceWrite,
                auto_review: true,
            };
            decide(
                call,
                &PermissionContext::new(axes, Boundary::OutsideSandbox, &rules),
            )
        };
        let rules_only = GranularApprovalPolicy {
            rules: true,
            ..GranularApprovalPolicy::default()
        };
        assert_eq!(
            decide_with_policy(rules_only, &guarded).action,
            DecisionAction::Ask
        );
        assert_eq!(
            decide_with_policy(rules_only, &ordinary).action,
            DecisionAction::Deny
        );

        let permissions = SessionPermissions::from_axes(
            PermissionAxes::new(
                SandboxMode::WorkspaceWrite,
                ApprovalPolicy::Granular(rules_only),
            ),
            rules.clone(),
            true,
        );
        assert!(!permissions.file_access().write_outside);
        assert!(permissions.tool_file_access().write_outside);

        let sandbox_only = GranularApprovalPolicy {
            sandbox_approval: true,
            ..GranularApprovalPolicy::default()
        };
        assert_eq!(
            decide_with_policy(sandbox_only, &guarded).action,
            DecisionAction::Deny
        );
        assert_eq!(
            decide_with_policy(sandbox_only, &ordinary).action,
            DecisionAction::Review
        );
    }

    #[test]
    fn granular_approval_policy_cli_format_preserves_enabled_categories() {
        let policy: ApprovalPolicy = "granular:project-mcp, rules".parse().unwrap();
        assert_eq!(
            policy,
            ApprovalPolicy::Granular(GranularApprovalPolicy {
                project_mcp: true,
                rules: true,
                ..GranularApprovalPolicy::default()
            })
        );
        assert_eq!(policy.to_string(), "granular:rules,project-mcp");
        assert_eq!(policy.to_string().parse(), Ok(policy));
        assert!(
            "granular:request-permissions"
                .parse::<ApprovalPolicy>()
                .is_err()
        );
    }

    #[test]
    fn untrusted_approval_applies_to_confined_commands_and_honors_standing_rules() {
        let rules =
            rules(r#"{"allow":["Bash(git status:*)"],"ask":["Bash(git status --porcelain:*)"]}"#);
        let axes = PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::UnlessTrusted);
        let context =
            PermissionContext::new(axes, Boundary::InsideSandbox, &rules).with_sandbox_active(true);
        for (command, expected) in [
            ("git status", DecisionAction::Allow),
            ("git status --porcelain", DecisionAction::Ask),
            ("git status && git diff", DecisionAction::Ask),
            ("git diff", DecisionAction::Ask),
        ] {
            let input = json!({"command": command});
            let result = decide(&PermissionCall::new("bash", &input), &context);
            assert_eq!(result.action, expected, "{command}: {}", result.reason);
        }
        let read = json!({"path": "source.txt"});
        assert_eq!(
            decide(&PermissionCall::new("read", &read), &context).action,
            DecisionAction::Allow
        );
        assert_eq!(
            serde_json::to_value(crate::protocol::ApprovalPolicy::from(axes.approval)).unwrap(),
            "untrusted"
        );
        assert_eq!(
            "untrusted".parse::<ApprovalPolicy>().unwrap(),
            axes.approval
        );
    }

    fn render_for(preset: PermissionPreset, sandbox_active: bool, boundary: Boundary) -> String {
        let rules = PermissionRules::empty();
        let context = PermissionContext::new(preset.axes(), boundary, &rules)
            .with_sandbox_active(sandbox_active);
        render_permissions_instructions(&context)
    }

    #[test]
    fn permissions_instructions_report_full_access_as_unconfined() {
        let text = render_for(
            PermissionPreset::FullAccess,
            false,
            Boundary::OutsideSandbox,
        );
        assert!(
            text.contains("<permission_profile type=\"disabled\">"),
            "{text}"
        );
        assert!(
            text.contains("no sandbox confines this session's shell commands"),
            "{text}"
        );
        assert!(!text.contains("type=\"managed\""), "{text}");
        assert!(
            text.contains("There is no sandbox to escalate out of"),
            "{text}"
        );
    }

    #[test]
    fn permissions_instructions_report_an_active_workspace_write_sandbox() {
        let text = render_for(
            PermissionPreset::AskForApproval,
            true,
            Boundary::InsideSandbox,
        );
        assert!(
            text.contains("<permission_profile type=\"managed\">"),
            "{text}"
        );
        assert!(text.contains("sandbox_mode is `workspace-write`"), "{text}");
        assert!(
            text.contains("Calls that stay inside the sandbox run without asking"),
            "{text}"
        );
        assert!(text.contains("require_escalated"), "{text}");
        assert!(!text.contains("disabled"), "{text}");
    }

    #[test]
    fn permissions_instructions_report_an_unavailable_sandbox_rather_than_the_preset() {
        let text = render_for(
            PermissionPreset::AskForApproval,
            false,
            Boundary::SandboxUnavailable,
        );
        assert!(
            text.contains("<permission_profile type=\"disabled\">"),
            "{text}"
        );
        assert!(
            text.contains("no sandbox confines this session's shell commands"),
            "{text}"
        );
        assert!(
            !text.contains("run inside this sandbox without an approval prompt"),
            "an unavailable sandbox must not claim commands are confined: {text}"
        );
    }

    #[test]
    fn permissions_instructions_report_read_only_mode() {
        let text = render_for(PermissionPreset::ReadOnly, true, Boundary::InsideSandbox);
        assert!(text.contains("sandbox_mode is `read-only`"), "{text}");
        assert!(text.contains("only permits reading files"), "{text}");
    }

    #[test]
    fn permissions_instructions_track_plan_mode_as_read_only() {
        let rules = PermissionRules::empty();
        let mut permissions =
            SessionPermissions::new(PermissionPreset::FullAccess, PermissionRules::empty(), true);
        permissions
            .plan
            .activate(&mut permissions.axes.sandbox_mode);
        let context = permissions.context(Boundary::InsideSandbox);
        let text = render_permissions_instructions(&context);
        assert!(text.contains("sandbox_mode is `read-only`"), "{text}");
        let _ = rules;
    }

    #[test]
    fn full_access_reports_no_confinement_even_when_sandbox_active_is_stale() {
        // `build_command_executor` bypasses the sandbox under full access, so a
        // lingering `sandbox_active = true` must not turn into a claim of
        // confinement.
        let text = crate::runtime::active_system_prompt(
            "base",
            &SessionPermissions::new(PermissionPreset::FullAccess, PermissionRules::empty(), true),
        );
        assert!(
            text.contains("no sandbox confines this session's shell commands"),
            "{text}"
        );
        assert!(!text.contains("run inside this sandbox"), "{text}");
    }

    #[test]
    fn plan_mode_under_full_access_still_reports_an_active_sandbox() {
        // Plan mode narrows the preset to read-only, and the executor branch
        // for full access is therefore not taken.
        let mut permissions =
            SessionPermissions::new(PermissionPreset::FullAccess, PermissionRules::empty(), true);
        permissions
            .plan
            .activate(&mut permissions.axes.sandbox_mode);
        let text = crate::runtime::active_system_prompt("base", &permissions);
        assert!(text.contains("sandbox_mode is `read-only`"), "{text}");
        assert!(text.contains("run inside this sandbox"), "{text}");
    }

    #[test]
    fn permissions_instructions_note_outside_sandbox_calls_follow_the_policy() {
        let text = render_for(
            PermissionPreset::AskForApproval,
            true,
            Boundary::OutsideSandbox,
        );
        assert!(text.contains("This call leaves the sandbox"), "{text}");
    }

    fn rules(text: &str) -> PermissionRules {
        PermissionRules::from_json(text).expect("valid permission rules")
    }

    fn context<'a>(
        preset: PermissionPreset,
        boundary: Boundary,
        rules: &'a PermissionRules,
    ) -> PermissionContext<'a> {
        PermissionContext::new(preset.axes(), boundary, rules)
    }

    fn decide_for(name: &str, input: &Value, context: &PermissionContext<'_>) -> Decision {
        decide(&PermissionCall::new(name, input), context)
    }

    fn write_call(path: &str) -> Value {
        json!({"path": path, "content": ""})
    }

    #[test]
    fn presets_map_to_sandbox_modes() {
        let expected = [
            (
                PermissionPreset::AskForApproval,
                SandboxMode::WorkspaceWrite,
            ),
            (PermissionPreset::ApproveForMe, SandboxMode::WorkspaceWrite),
            (PermissionPreset::FullAccess, SandboxMode::DangerFullAccess),
            (PermissionPreset::ReadOnly, SandboxMode::ReadOnly),
        ];
        assert_eq!(expected.len(), PermissionPreset::ALL.len());
        for (preset, sandbox) in expected {
            assert_eq!(preset.sandbox_mode(), sandbox, "preset {preset}");
        }
    }

    #[test]
    fn presets_round_trip_through_text_and_json() {
        for preset in PermissionPreset::ALL {
            assert_eq!(preset.to_string().parse::<PermissionPreset>(), Ok(preset));
            assert_eq!(
                serde_json::from_str::<PermissionPreset>(&format!("\"{preset}\"")).unwrap(),
                preset
            );
        }
        assert_eq!(
            "ask_for_approval".parse::<PermissionPreset>(),
            Ok(PermissionPreset::AskForApproval)
        );
        assert_eq!(
            "readonly".parse::<PermissionPreset>(),
            Ok(PermissionPreset::ReadOnly)
        );
        assert!("plan".parse::<PermissionPreset>().is_err());
        assert!("default".parse::<PermissionPreset>().is_err());
        assert!("accept-edits".parse::<PermissionPreset>().is_err());
        assert!("bypass".parse::<PermissionPreset>().is_err());

        assert_eq!(
            serde_json::to_string(&PermissionPreset::AskForApproval).unwrap(),
            "\"ask-for-approval\""
        );
        assert_eq!(
            serde_json::to_string(&PermissionPreset::ApproveForMe).unwrap(),
            "\"approve-for-me\""
        );
        assert_eq!(
            serde_json::to_string(&PermissionPreset::FullAccess).unwrap(),
            "\"full-access\""
        );
        assert_eq!(
            serde_json::to_string(&PermissionPreset::ReadOnly).unwrap(),
            "\"read-only\""
        );
    }

    #[test]
    fn sandbox_modes_round_trip_through_text_and_json() {
        for (text, mode) in [
            ("read-only", SandboxMode::ReadOnly),
            ("workspace-write", SandboxMode::WorkspaceWrite),
            ("danger-full-access", SandboxMode::DangerFullAccess),
        ] {
            assert_eq!(mode.to_string(), text);
            assert_eq!(text.parse::<SandboxMode>(), Ok(mode));
            assert_eq!(serde_json::to_string(&mode).unwrap(), format!("\"{text}\""));
        }
    }

    #[test]
    fn classifies_tools_and_fails_closed() {
        for name in [
            "read",
            "grep",
            "find",
            "ls",
            "ask",
            "lsp",
            "lsp_diagnostics",
            "history",
        ] {
            assert_eq!(
                classify_tool(name, &json!({})),
                ToolCapability::ReadOnly,
                "{name}"
            );
        }
        for name in ["goal", "todo"] {
            assert_eq!(
                classify_tool(name, &json!({})),
                ToolCapability::State,
                "{name}"
            );
        }
        for name in ["write", "edit"] {
            assert_eq!(
                classify_tool(name, &json!({})),
                ToolCapability::FileWrite,
                "{name}"
            );
        }
        assert_eq!(
            classify_tool("bash", &json!({"command": "ls"})),
            ToolCapability::Shell
        );
        assert_eq!(
            classify_tool("process", &json!({"action": "read"})),
            ToolCapability::ReadOnly
        );
        assert_eq!(
            classify_tool("process", &json!({"action": "status"})),
            ToolCapability::ReadOnly
        );
        assert_eq!(
            classify_tool("process", &json!({"action": "start"})),
            ToolCapability::Shell
        );
        for action in ["list", "workspaces", "status", "wait", "result"] {
            assert_eq!(
                classify_tool("subagent", &json!({"action": action})),
                ToolCapability::ReadOnly,
                "{action}"
            );
        }
        for action in ["start", "cancel"] {
            assert_eq!(
                classify_tool("subagent", &json!({"action": action})),
                ToolCapability::Subagent,
                "{action}"
            );
        }
        assert_eq!(
            classify_tool("mcp__github__create_issue", &json!({})),
            ToolCapability::Mcp
        );
        for name in ["codemode", "tool_search", "unknown_tool", ""] {
            assert_eq!(
                classify_tool(name, &json!({})),
                ToolCapability::Other,
                "{name}"
            );
        }
    }

    #[test]
    fn parses_and_matches_every_rule_form() {
        let rules = rules(
            r#"{
                "allow": ["Read(src/**)", "Bash(git status:*)", "webfetch"],
                "ask": ["Edit(*.md)"],
                "deny": ["Mcp(github/create_issue)", "Write(.git/**)"]
            }"#,
        );
        assert_eq!(rules.allow_rules().len(), 3);
        assert_eq!(rules.ask_rules().len(), 1);
        assert_eq!(rules.deny_rules().len(), 2);
        assert!(!rules.is_empty());

        assert!(
            rules
                .allow_match(&PermissionCall::new(
                    "read",
                    &json!({"path": "src/main.rs"})
                ))
                .is_some()
        );
        assert!(
            rules
                .allow_match(&PermissionCall::new(
                    "read",
                    &json!({"path": "docs/main.rs"})
                ))
                .is_none()
        );
        assert!(
            rules
                .allow_match(&PermissionCall::new(
                    "bash",
                    &json!({"command": "git status -sb"})
                ))
                .is_some()
        );
        assert!(
            rules
                .allow_match(&PermissionCall::new("webfetch", &json!({})))
                .is_some()
        );
        assert!(
            rules
                .ask_match(&PermissionCall::new("edit", &write_call("NOTES.md")))
                .is_some()
        );
        assert!(
            rules
                .deny_match(&PermissionCall::new(
                    "mcp__github__create_issue",
                    &json!({})
                ))
                .is_some()
        );
        let dashed = RuleMatcher::parse("Mcp(my-server/create-issue)").expect("mcp rule");
        assert!(dashed.matches(
            &PermissionCall::new("mcp__my_server__create_issue", &json!({})),
            RuleAction::Deny
        ));
        assert!(!dashed.matches(
            &PermissionCall::new("mcp__my_server__other", &json!({})),
            RuleAction::Deny
        ));
    }

    #[test]
    fn browser_aliases_match_the_same_rules_without_changing_rule_precedence() {
        let input = json!({"action": "tabs"});
        let rules = rules(r#"{"allow":["browser_use"],"ask":["Browser"],"deny":["BROWSER_USE"]}"#);
        for name in ["browser", "browser_use"] {
            let call = PermissionCall::new(name, &input);
            assert!(rules.allow_match(&call).is_some());
            assert!(rules.ask_match(&call).is_some());
            assert!(rules.deny_match(&call).is_some());
            let axes = PermissionAxes::new(SandboxMode::DangerFullAccess, ApprovalPolicy::Never);
            let context = PermissionContext::new(axes, Boundary::OutsideSandbox, &rules);
            let decision = decide(&call, &context);
            assert_eq!(decision.action, DecisionAction::Deny);
            assert!(
                decision.reason.contains("denied by permission rule"),
                "{decision:?}"
            );
        }
    }

    #[test]
    fn rule_display_round_trips() {
        for text in [
            "Bash(git status:*)",
            "Read(src/**)",
            "Mcp(github/create)",
            "WebSearch(*internal*)",
            "todo",
        ] {
            let matcher = RuleMatcher::parse(text).expect("rule");
            assert_eq!(matcher.to_string(), text);
        }
    }

    #[test]
    fn web_search_rules_apply_to_the_transmitted_query() {
        let configured = rules(
            r#"{
            "deny": ["WebSearch(*private/*)"],
            "ask": ["WebSearch(*private*)"]
        }"#,
        );
        let context = PermissionContext::new(
            PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::OnRequest),
            Boundary::InsideSandbox,
            &configured,
        );
        for (query, expected) in [
            ("  look up\nPRIVATE/doc  ", DecisionAction::Deny),
            ("How to keep files private", DecisionAction::Ask),
            ("Public documentation", DecisionAction::Allow),
        ] {
            let input = json!({"query": query});
            assert_eq!(decide_for("web_search", &input, &context).action, expected);
            assert!(
                configured
                    .deny_match(&PermissionCall::new("web_fetch", &input))
                    .is_none()
            );
        }
        let rule = RuleMatcher::parse("WebSearch").unwrap();
        assert!(rule.matches(
            &PermissionCall::new("web_search", &json!({})),
            RuleAction::Deny
        ));
    }

    #[test]
    fn rejects_malformed_rules() {
        for bad in [
            r#"{"allow": "Read(src/**)"}"#,
            r#"{"allow": [1]}"#,
            r#"{"allow": [""]}"#,
            r#"{"allow": ["Bash(:*)"]}"#,
            r#"{"allow": ["Bash(git status"]}"#,
            r#"{"allow": ["Bash(git status; rm -rf /:*)"]}"#,
            r#"{"allow": ["Read(../secret)"]}"#,
            r#"{"allow": ["Grep(src/**)"]}"#,
            r#"{"allow": ["Mcp(github)"]}"#,
            r#"{"allow": ["Mcp(github/a/b)"]}"#,
            r#"{"permit": []}"#,
            r#"[]"#,
        ] {
            assert!(
                PermissionRules::from_json(bad).is_err(),
                "expected {bad} to be rejected"
            );
        }
        assert!(PermissionRules::from_json("{").is_err());
    }

    #[test]
    fn deny_beats_ask_beats_allow() {
        let call = json!({"command": "git status"});
        let all = rules(
            r#"{
                "allow": ["Bash(git status:*)"],
                "ask": ["Bash(git status:*)"],
                "deny": ["Bash(git status:*)"]
            }"#,
        );
        let ctx = context(PermissionPreset::FullAccess, Boundary::OutsideSandbox, &all);
        assert_eq!(decide_for("bash", &call, &ctx).action, DecisionAction::Deny);

        let ask_and_allow = rules(
            r#"{
                "allow": ["Bash(git status:*)"],
                "ask": ["Bash(git status:*)"]
            }"#,
        );
        let ctx = context(
            PermissionPreset::AskForApproval,
            Boundary::OutsideSandbox,
            &ask_and_allow,
        );
        assert_eq!(decide_for("bash", &call, &ctx).action, DecisionAction::Ask);

        let allow_only = rules(r#"{"allow": ["Bash(git status:*)"]}"#);
        let ctx = context(
            PermissionPreset::FullAccess,
            Boundary::OutsideSandbox,
            &allow_only,
        );
        let decision = decide_for("bash", &call, &ctx);
        assert_eq!(decision.action, DecisionAction::Allow);
        assert_eq!(
            decision.reason, "full access",
            "full access allows before any rule is consulted"
        );

        let ctx = context(
            PermissionPreset::AskForApproval,
            Boundary::OutsideSandbox,
            &allow_only,
        );
        let decision = decide_for("bash", &call, &ctx);
        assert_eq!(decision.action, DecisionAction::Allow);
        assert!(decision.reason.contains("Bash(git status:*)"));
    }

    #[test]
    fn allow_rules_cannot_remove_confinement() {
        let make = json!({"command": "make test"});

        // A standing grant is a grant for one call, not permission to run
        // unconfined under an approval policy that never asks.
        let allow_make = rules(r#"{"allow": ["Bash(make:*)"]}"#);
        let never = PermissionContext::new(
            PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::Never),
            Boundary::OutsideSandbox,
            &allow_make,
        );
        let decision = decide_for("bash", &make, &never);
        assert_eq!(decision.action, DecisionAction::Deny, "{decision:?}");
        assert!(
            decision
                .reason
                .contains("outside the session's confinement")
                && decision.reason.contains("never"),
            "{decision:?}"
        );

        let unavailable = PermissionContext::new(
            PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::Never),
            Boundary::SandboxUnavailable,
            &allow_make,
        );
        let decision = decide_for("bash", &make, &unavailable);
        assert_eq!(decision.action, DecisionAction::Deny, "{decision:?}");
        assert!(
            decision.reason.contains("no sandbox is available")
                && decision.reason.contains("never"),
            "{decision:?}"
        );

        // Inside the approval policy, the same rule is still a standing grant.
        let on_request = PermissionContext::new(
            PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::OnRequest),
            Boundary::OutsideSandbox,
            &allow_make,
        );
        let decision = decide_for("bash", &make, &on_request);
        assert_eq!(decision.action, DecisionAction::Allow, "{decision:?}");
        assert!(decision.reason.contains("Bash(make:*)"), "{decision:?}");

        // A read-only sandbox denies the write whatever the rules allow.
        let allow_write = rules(r#"{"allow": ["Write(src/**)"]}"#);
        let read_only = context(
            PermissionPreset::ReadOnly,
            Boundary::InsideSandbox,
            &allow_write,
        );
        let decision = decide_for("write", &write_call("src/main.rs"), &read_only);
        assert_eq!(decision.action, DecisionAction::Deny, "{decision:?}");
        assert!(
            decision.reason.contains("read-only sandbox"),
            "{decision:?}"
        );
    }

    #[test]
    fn legacy_process_prefix_applies_to_bash_with_the_same_bounds() {
        let directory = tempfile::tempdir().unwrap();
        let user_path = directory.path().join("permissions.json");
        fs::write(
            &user_path,
            r#"{"allow":["Bash(git status:*)","ProcessStart(cargo test:*)"]}"#,
        )
        .unwrap();
        let project = rules(r#"{"ask":["ProcessStart(cargo test --release:*)"]}"#);
        let rules = load_layers(Some(&user_path), &project).unwrap();
        let allowed = context(
            PermissionPreset::AskForApproval,
            Boundary::OutsideSandbox,
            &rules,
        );
        let bash = json!({"command": "git status --short"});
        let legacy_prefix = json!({"command": "cargo test --locked"});
        assert_eq!(
            decide_for("bash", &bash, &allowed).action,
            DecisionAction::Allow
        );
        assert_eq!(
            decide_for("bash", &legacy_prefix, &allowed).action,
            DecisionAction::Allow
        );

        for (tool, input) in [
            ("bash", json!({"command": "git status $path"})),
            (
                "write_stdin",
                json!({"sessionId": "s", "chars": "cargo test\n"}),
            ),
            ("bash", json!({"command": "cargo test --release"})),
            ("bash", json!({"command": "cargo test; echo done"})),
        ] {
            assert_eq!(
                decide_for(tool, &input, &allowed).action,
                DecisionAction::Ask,
                "{input}"
            );
        }
        let never = PermissionContext::new(
            PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::Never),
            Boundary::OutsideSandbox,
            &rules,
        );
        assert_eq!(
            decide_for("bash", &bash, &never).action,
            DecisionAction::Deny
        );
        assert_eq!(
            decide_for("bash", &legacy_prefix, &never).action,
            DecisionAction::Deny
        );
    }

    #[test]
    fn allow_rules_never_cover_compound_commands() {
        let rules = rules(
            r#"{
                "allow": ["Bash(git status:*)"],
                "ask": ["Bash(git push:*)"],
                "deny": ["Bash(rm:*)"]
            }"#,
        );
        let ctx = context(
            PermissionPreset::AskForApproval,
            Boundary::InsideSandbox,
            &rules,
        );

        let chained = json!({"command": "git status; ls"});
        let call = PermissionCall::new("bash", &chained);
        assert!(rules.allow_match(&call).is_none());
        assert_eq!(decide(&call, &ctx).action, DecisionAction::Allow);

        let destructive = json!({"command": "ls; rm -rf /"});
        let call = PermissionCall::new("bash", &destructive);
        assert!(rules.allow_match(&call).is_none());
        assert_eq!(decide(&call, &ctx).action, DecisionAction::Deny);

        let substituted = json!({"command": "echo $(rm -rf /)"});
        let call = PermissionCall::new("bash", &substituted);
        assert!(rules.allow_match(&call).is_none());
        assert_eq!(decide(&call, &ctx).action, DecisionAction::Deny);

        let pushed = json!({"command": "ls && git push --force"});
        let call = PermissionCall::new("bash", &pushed);
        assert!(rules.ask_match(&call).is_some());
        assert_eq!(decide(&call, &ctx).action, DecisionAction::Ask);

        let plain = json!({"command": "git status --short"});
        let call = PermissionCall::new("bash", &plain);
        assert!(rules.allow_match(&call).is_some());
    }

    #[test]
    fn path_rules_match_workspace_relative_paths_only() {
        let rules = rules(r#"{"allow": ["Write(src/**)"]}"#);
        for path in [
            "src/main.rs",
            "src/nested/deep.rs",
            "./src/main.rs",
            "@src/main.rs",
        ] {
            assert!(
                rules
                    .allow_match(&PermissionCall::new("write", &write_call(path)))
                    .is_some(),
                "{path}"
            );
        }
        for path in [
            "docs/main.rs",
            "/abs/src/main.rs",
            "src/../src/main.rs",
            "../src/main.rs",
            "",
        ] {
            assert!(
                rules
                    .allow_match(&PermissionCall::new("write", &write_call(path)))
                    .is_none(),
                "{path}"
            );
        }
        assert!(
            rules
                .allow_match(&PermissionCall::new("edit", &write_call("src/main.rs")))
                .is_none()
        );

        // A rule authored in the `@` form selects the same files.
        let at_rule = RuleMatcher::parse("Write(@src/**)").expect("rule");
        assert!(at_rule.matches(
            &PermissionCall::new("write", &write_call("@src/main.rs")),
            RuleAction::Allow
        ));
        let ask_rules = PermissionRules::from_json(r#"{"ask": ["Edit(*.md)"]}"#)
            .expect("valid permission rules");
        assert!(
            ask_rules
                .ask_match(&PermissionCall::new("edit", &write_call("@NOTES.md")))
                .is_some()
        );
    }

    #[test]
    fn protected_paths_are_denied_even_when_allowed_by_rules() {
        let rules = rules(r#"{"allow": ["Read(.env)", "Write(.git/**)", "Edit(.env)"]}"#);
        let ctx = context(
            PermissionPreset::FullAccess,
            Boundary::InsideSandbox,
            &rules,
        );

        assert_eq!(
            decide_for("read", &json!({"path": ".env"}), &ctx).action,
            DecisionAction::Deny
        );
        assert_eq!(
            decide_for("write", &write_call(".git/config"), &ctx).action,
            DecisionAction::Deny
        );
        assert_eq!(
            decide_for("edit", &write_call("nested/.env"), &ctx).action,
            DecisionAction::Deny
        );
        assert!(
            decide_for("read", &json!({"path": "src/.envrc"}), &ctx).is_allowed(),
            "only .env itself is protected"
        );

        let protected_boundary = context(
            PermissionPreset::FullAccess,
            Boundary::ProtectedPath,
            &rules,
        );
        assert_eq!(
            decide_for("read", &json!({"path": "README.md"}), &protected_boundary).action,
            DecisionAction::Deny
        );
        assert!(is_protected_path(Path::new("/repo/.git/HEAD")));
        assert!(is_protected_path(Path::new(".env")));
        assert!(!is_protected_path(Path::new("src/env.rs")));

        // `@.env` and `@.git/config` reach the same files: the file layer
        // strips one leading `@`, so the policy and path rules must too.
        assert!(is_protected_path(Path::new("@.env")));
        assert!(is_protected_path(Path::new("@.git/config")));
        // Exactly one `@` is stripped, matching the file layer: `@@.env` is a
        // file named `@.env`, not the protected `.env`.
        assert!(!is_protected_path(Path::new("@@.env")));
        assert!(!is_protected_path(Path::new("@@.git/config")));
        assert_eq!(
            decide_for("write", &write_call("@.env"), &ctx).action,
            DecisionAction::Deny
        );
        assert_eq!(
            decide_for("edit", &write_call("@.git/config"), &ctx).action,
            DecisionAction::Deny
        );
    }

    #[test]
    fn plan_mode_allows_read_only_calls_and_confined_shell() {
        let empty_rules = PermissionRules::empty();
        let ctx = context(
            PermissionPreset::AskForApproval,
            Boundary::InsideSandbox,
            &empty_rules,
        )
        .with_plan_active(true)
        .with_sandbox_active(true);

        for (name, input) in [
            ("read", json!({"path": "src/main.rs"})),
            ("grep", json!({"pattern": "x", "path": "."})),
            ("todo", json!({"action": "list"})),
            ("exit_plan_mode", json!({})),
        ] {
            assert!(
                decide_for(name, &input, &ctx).is_allowed(),
                "{name} should be allowed in plan mode"
            );
        }
        assert!(decide_for("bash", &json!({"command": "ls"}), &ctx).is_allowed());

        for (name, input) in [
            ("write", write_call("src/main.rs")),
            ("edit", json!({"path": "src/main.rs", "edits": []})),
            ("subagent", json!({"action": "start"})),
            ("mcp__github__create_issue", json!({})),
            ("codemode", json!({"code": "1"})),
        ] {
            assert_eq!(
                decide_for(name, &input, &ctx).action,
                DecisionAction::Deny,
                "{name}"
            );
        }

        let no_sandbox = context(
            PermissionPreset::AskForApproval,
            Boundary::InsideSandbox,
            &empty_rules,
        )
        .with_plan_active(true)
        .with_sandbox_active(false);
        assert_eq!(
            decide_for("bash", &json!({"command": "ls"}), &no_sandbox).action,
            DecisionAction::Deny,
            "plan mode needs a working sandbox for shell commands"
        );

        let escalated = context(
            PermissionPreset::AskForApproval,
            Boundary::OutsideSandbox,
            &empty_rules,
        )
        .with_plan_active(true)
        .with_sandbox_active(true);
        assert_eq!(
            decide_for("bash", &json!({"command": "ls"}), &escalated).action,
            DecisionAction::Deny,
            "plan mode never allows shell commands outside the sandbox"
        );

        let deny_read = rules(r#"{"deny": ["read"]}"#);
        let ctx = context(
            PermissionPreset::AskForApproval,
            Boundary::InsideSandbox,
            &deny_read,
        )
        .with_plan_active(true)
        .with_sandbox_active(true);
        assert_eq!(
            decide_for("read", &json!({"path": "src/main.rs"}), &ctx).action,
            DecisionAction::Deny
        );

        let ask_write = rules(r#"{"ask": ["write"]}"#);
        let ctx = context(
            PermissionPreset::AskForApproval,
            Boundary::InsideSandbox,
            &ask_write,
        )
        .with_plan_active(true)
        .with_sandbox_active(true);
        assert_eq!(
            decide_for("write", &write_call("src/main.rs"), &ctx).action,
            DecisionAction::Deny,
            "an ask rule must not bypass plan mode"
        );
    }

    #[test]
    fn plan_state_restores_the_previous_sandbox_mode_across_serde() {
        let mut mode = SandboxMode::WorkspaceWrite;
        let mut state = PlanState::new();
        assert!(!state.is_active());
        assert_eq!(state.plan(), None);
        assert_eq!(state.previous_sandbox_mode(), None);

        state.activate(&mut mode);
        assert!(state.is_active());
        assert_eq!(state.plan(), None, "plan mode may start without text");
        assert_eq!(mode, SandboxMode::ReadOnly);
        assert_eq!(
            state.previous_sandbox_mode(),
            Some(SandboxMode::WorkspaceWrite)
        );

        state.set_plan("investigate the bug");
        assert_eq!(state.plan(), Some("investigate the bug"));

        let encoded = serde_json::to_value(&state).expect("serialize plan state");
        assert_eq!(
            encoded,
            json!({
                "active": true,
                "plan": "investigate the bug",
                "previousSandboxMode": "workspace-write",
            })
        );
        let decoded: PlanState = serde_json::from_value(encoded).expect("deserialize plan state");
        assert_eq!(decoded, state);

        state.activate(&mut mode);
        assert_eq!(
            state.plan(),
            Some("investigate the bug"),
            "re-entering plan mode keeps submitted text"
        );

        state.deactivate(&mut mode);
        assert!(!state.is_active());
        assert_eq!(mode, SandboxMode::WorkspaceWrite);
        assert_eq!(state.plan(), None);
        assert_eq!(state.previous_sandbox_mode(), None);

        assert_eq!(
            serde_json::from_value::<PlanState>(json!({})).expect("empty plan state"),
            PlanState::default()
        );
    }

    #[test]
    fn legacy_plan_state_adopts_the_restored_sandbox_mode() {
        let legacy: PlanState = serde_json::from_value(json!({
            "active": true,
            "previousPreset": "ask-for-approval",
        }))
        .expect("deserialize a legacy plan state");
        assert!(legacy.is_active());
        assert_eq!(
            legacy.previous_sandbox_mode(),
            None,
            "the legacy preset field is not the recorded sandbox mode"
        );
        let mut permissions = SessionPermissions::from_axes(
            PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::OnRequest),
            PermissionRules::empty(),
            true,
        );
        permissions.plan = legacy;
        permissions.plan.adopt(permissions.axes.sandbox_mode);
        permissions.enter_plan();
        assert_eq!(permissions.effective_sandbox_mode(), SandboxMode::ReadOnly);
        permissions.leave_plan();
        assert_eq!(
            permissions.effective_sandbox_mode(),
            SandboxMode::WorkspaceWrite,
            "leaving the plan restores the mode it narrowed"
        );
    }

    #[test]
    fn full_access_removes_the_filesystem_boundary() {
        let full = SessionPermissions::new(
            PermissionPreset::FullAccess,
            PermissionRules::empty(),
            false,
        );
        assert_eq!(
            full.file_access(),
            FileAccess {
                read_outside: true,
                write_outside: true
            }
        );
        // Reads follow the sandbox's read view, so every mode reads outside.
        // An outside write needs either no sandbox or an approval that can
        // grant it, so `never` keeps the workspace boundary.
        for preset in [
            PermissionPreset::AskForApproval,
            PermissionPreset::ApproveForMe,
        ] {
            let permissions = SessionPermissions::new(preset, PermissionRules::empty(), true);
            assert_eq!(
                permissions.file_access(),
                FileAccess {
                    read_outside: true,
                    write_outside: true
                },
                "{preset}"
            );
        }
        let read_only =
            SessionPermissions::new(PermissionPreset::ReadOnly, PermissionRules::empty(), true);
        assert_eq!(
            read_only.file_access(),
            FileAccess {
                read_outside: true,
                write_outside: false
            }
        );
        let never = SessionPermissions::from_axes(
            PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::Never),
            PermissionRules::empty(),
            true,
        );
        assert_eq!(
            never.file_access(),
            FileAccess {
                read_outside: true,
                write_outside: false
            }
        );
    }

    #[test]
    fn effective_sandbox_mode_tracks_plan_state() {
        let mut permissions = SessionPermissions::new(
            PermissionPreset::FullAccess,
            PermissionRules::empty(),
            false,
        );
        assert_eq!(
            permissions.effective_sandbox_mode(),
            SandboxMode::DangerFullAccess
        );
        permissions.enter_plan();
        // Plan mode narrows only the sandbox mode, so full access's `never`
        // approval policy leaves axes that match no bundle.
        assert_eq!(permissions.preset, PermissionPreset::Custom);
        assert_eq!(permissions.effective_sandbox_mode(), SandboxMode::ReadOnly);
        permissions.leave_plan();
        assert_eq!(permissions.preset, PermissionPreset::FullAccess);
        assert_eq!(
            permissions.effective_sandbox_mode(),
            SandboxMode::DangerFullAccess
        );
    }

    #[test]
    fn full_access_allows_outside_calls() {
        let rules = PermissionRules::empty();
        let ctx = context(
            PermissionPreset::FullAccess,
            Boundary::OutsideSandbox,
            &rules,
        );
        assert!(decide_for("bash", &json!({"command": "make"}), &ctx).is_allowed());
        assert!(decide_for("write", &write_call("/tmp/x"), &ctx).is_allowed());
        assert_eq!(
            decide_for("read", &json!({"path": ".env"}), &ctx).action,
            DecisionAction::Deny
        );
    }

    #[test]
    fn read_only_preset_gates_writes_shell_and_other_tools() {
        let rules = PermissionRules::empty();
        let inside = context(PermissionPreset::ReadOnly, Boundary::InsideSandbox, &rules);
        assert_eq!(
            decide_for("write", &write_call("src/main.rs"), &inside).action,
            DecisionAction::Deny
        );
        assert!(decide_for("bash", &json!({"command": "ls"}), &inside).is_allowed());
        // MCP, subagent, and CodeMode calls have no shell confinement to
        // leave, so a boundary reported as inside is allowed.
        assert!(decide_for("subagent", &json!({"action": "start"}), &inside).is_allowed());
        assert!(decide_for("mcp__github__create_issue", &json!({}), &inside).is_allowed());
        assert!(decide_for("codemode", &json!({}), &inside).is_allowed());
        assert!(decide_for("read", &json!({"path": "src/main.rs"}), &inside).is_allowed());

        let outside = context(PermissionPreset::ReadOnly, Boundary::OutsideSandbox, &rules);
        assert_eq!(
            decide_for("bash", &json!({"command": "make"}), &outside).action,
            DecisionAction::Ask
        );
        let unavailable = context(
            PermissionPreset::ReadOnly,
            Boundary::SandboxUnavailable,
            &rules,
        );
        assert_eq!(
            decide_for("bash", &json!({"command": "make"}), &unavailable).action,
            DecisionAction::Ask
        );
    }

    #[test]
    fn read_only_preset_allows_desktop_inspection_and_denies_element_invocation() {
        let rules = PermissionRules::empty();
        let read_only = context(PermissionPreset::ReadOnly, Boundary::InsideSandbox, &rules);
        let observe = json!({"action": "accessibility", "desktopSessionId": "desktop"});
        let invoke = json!({
            "action": "invoke",
            "desktopSessionId": "desktop",
            "snapshotId": "snapshot",
            "elementId": "element"
        });
        assert!(decide_for("computer_use", &observe, &read_only).is_allowed());
        assert_eq!(
            decide_for("computer_use", &invoke, &read_only).action,
            DecisionAction::Deny
        );
    }

    #[test]
    fn ask_for_approval_allows_inside_and_asks_outside() {
        let rules = PermissionRules::empty();
        let inside = context(
            PermissionPreset::AskForApproval,
            Boundary::InsideSandbox,
            &rules,
        );
        assert!(decide_for("write", &write_call("src/main.rs"), &inside).is_allowed());
        assert!(decide_for("bash", &json!({"command": "make"}), &inside).is_allowed());

        let outside = context(
            PermissionPreset::AskForApproval,
            Boundary::OutsideSandbox,
            &rules,
        );
        assert_eq!(
            decide_for("write", &write_call("/tmp/x"), &outside).action,
            DecisionAction::Ask
        );
        assert_eq!(
            decide_for("bash", &json!({"command": "make"}), &outside).action,
            DecisionAction::Ask
        );
    }

    #[test]
    fn presets_expand_into_mode_policy_and_review() {
        assert_eq!(
            PermissionPreset::AskForApproval.axes(),
            PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::OnRequest)
        );
        assert_eq!(
            PermissionPreset::ApproveForMe.axes(),
            PermissionAxes {
                sandbox_mode: SandboxMode::WorkspaceWrite,
                approval: ApprovalPolicy::OnRequest,
                auto_review: true,
            }
        );
        assert_eq!(
            PermissionPreset::FullAccess.axes(),
            PermissionAxes::new(SandboxMode::DangerFullAccess, ApprovalPolicy::Never)
        );
        assert_eq!(
            PermissionPreset::ReadOnly.axes(),
            PermissionAxes::new(SandboxMode::ReadOnly, ApprovalPolicy::OnRequest)
        );
        for preset in PermissionPreset::ALL {
            assert_eq!(preset.axes().matching_preset(), preset);
        }
        assert_eq!(
            PermissionAxes::new(SandboxMode::ReadOnly, ApprovalPolicy::Never).matching_preset(),
            PermissionPreset::Custom
        );
    }

    #[test]
    fn custom_round_trips_through_its_label() {
        assert_eq!(PermissionPreset::Custom.as_str(), "custom");
        assert_eq!(
            "custom".parse::<PermissionPreset>().unwrap(),
            PermissionPreset::Custom
        );
        assert_eq!(
            serde_json::to_value(PermissionPreset::Custom).unwrap(),
            json!("custom")
        );
        assert_eq!(
            serde_json::from_value::<PermissionPreset>(json!("custom")).unwrap(),
            PermissionPreset::Custom
        );
        assert_eq!(
            serde_json::from_value::<PermissionPreset>(json!("custom")).unwrap(),
            PermissionPreset::Custom
        );
    }

    #[test]
    fn workspace_write_with_on_request_allows_inside_and_asks_outside() {
        let rules = PermissionRules::empty();
        let axes = PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::OnRequest);
        let inside = PermissionContext::new(axes, Boundary::InsideSandbox, &rules);
        assert!(decide_for("bash", &json!({"command": "make"}), &inside).is_allowed());
        assert!(decide_for("write", &write_call("src/main.rs"), &inside).is_allowed());

        let outside = PermissionContext::new(axes, Boundary::OutsideSandbox, &rules);
        assert_eq!(
            decide_for("bash", &json!({"command": "make"}), &outside).action,
            DecisionAction::Ask
        );
        assert_eq!(
            decide_for("write", &write_call("/tmp/x"), &outside).action,
            DecisionAction::Ask
        );
    }

    #[test]
    fn approval_rules_cannot_override_plan_or_never() {
        let rules = rules(r#"{"ask":["Write(src/**)","Read(src/**)"]}"#);
        let plan = context(
            PermissionPreset::AskForApproval,
            Boundary::InsideSandbox,
            &rules,
        )
        .with_plan_active(true);
        let write = write_call("src/main.rs");
        assert_eq!(
            decide_for("write", &write, &plan).action,
            DecisionAction::Deny
        );
        assert_eq!(
            decide_for("read", &write, &plan).action,
            DecisionAction::Ask
        );
        let never = PermissionContext::new(
            PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::Never),
            Boundary::InsideSandbox,
            &rules,
        );
        assert_eq!(
            decide_for("read", &write, &never).action,
            DecisionAction::Deny
        );
    }

    #[test]
    fn never_policy_denies_outside_calls_instead_of_asking() {
        let rules = PermissionRules::empty();
        let axes = PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::Never);
        let outside = PermissionContext::new(axes, Boundary::OutsideSandbox, &rules);
        for (name, input) in [
            ("bash", json!({"command": "make"})),
            ("write", write_call("/tmp/x")),
        ] {
            let decision = decide_for(name, &input, &outside);
            assert_eq!(
                decision.action,
                DecisionAction::Deny,
                "{name}: {decision:?}"
            );
            assert!(decision.reason.contains("never"), "{decision:?}");
        }

        // `never` only refuses calls that leave the confinement; a confined
        // shell command and a workspace write still run without asking.
        let inside = PermissionContext::new(axes, Boundary::InsideSandbox, &rules);
        for (name, input) in [
            ("bash", json!({"command": "make"})),
            ("write", write_call("src/main.rs")),
        ] {
            assert_eq!(
                decide_for(name, &input, &inside).action,
                DecisionAction::Allow,
                "{name} stays inside the confinement"
            );
        }
    }

    #[test]
    fn mcp_calls_inside_the_sandbox_are_allowed_under_every_preset() {
        let rules = PermissionRules::empty();
        for preset in PermissionPreset::ALL {
            let ctx = context(preset, Boundary::InsideSandbox, &rules);
            let decision = decide_for("mcp__github__create_issue", &json!({}), &ctx);
            assert_eq!(
                decision.action,
                DecisionAction::Allow,
                "{preset}: {decision:?}"
            );
        }
    }

    #[test]
    fn unconfined_session_with_never_policy_denies_shell() {
        let rules = PermissionRules::empty();
        let axes = PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::Never);
        let ctx = PermissionContext::new(axes, Boundary::SandboxUnavailable, &rules)
            .with_sandbox_active(false);
        let decision = decide_for("bash", &json!({"command": "make"}), &ctx);
        assert_eq!(decision.action, DecisionAction::Deny, "{decision:?}");
    }

    #[test]
    fn approve_for_me_reviews_outside_calls_instead_of_asking() {
        let rules = PermissionRules::empty();
        let inside = context(
            PermissionPreset::ApproveForMe,
            Boundary::InsideSandbox,
            &rules,
        );
        assert!(decide_for("write", &write_call("src/main.rs"), &inside).is_allowed());
        assert!(decide_for("bash", &json!({"command": "make"}), &inside).is_allowed());

        let outside = context(
            PermissionPreset::ApproveForMe,
            Boundary::OutsideSandbox,
            &rules,
        );
        let decision = decide_for("bash", &json!({"command": "make"}), &outside);
        assert_eq!(decision.action, DecisionAction::Review);
        assert_ne!(decision.action, DecisionAction::Ask);
    }

    #[test]
    fn allow_rules_take_effect_before_preset_approval() {
        let rules = rules(r#"{"allow": ["Bash(make:*)"]}"#);
        for preset in [
            PermissionPreset::AskForApproval,
            PermissionPreset::ApproveForMe,
        ] {
            let ctx = context(preset, Boundary::OutsideSandbox, &rules);
            let decision = decide_for("bash", &json!({"command": "make test"}), &ctx);
            assert_eq!(decision.action, DecisionAction::Allow, "{preset}");
            assert!(decision.reason.contains("Bash(make:*)"));
        }
    }

    #[tokio::test]
    async fn auto_reviewer_trait_can_classify_a_review_request() {
        struct AllowAll;
        impl AutoReviewer for AllowAll {
            fn review<'a>(&'a self, _request: &'a ReviewRequest) -> ReviewFuture<'a> {
                Box::pin(async { ReviewDecision::Allow })
            }
        }

        let reviewer: Box<dyn AutoReviewer> = Box::new(AllowAll);
        let input = json!({"command": "make"});
        let request = ReviewRequest::new(
            &PermissionCall::new("bash", &input),
            Boundary::OutsideSandbox,
            PermissionPreset::ApproveForMe.axes(),
        );
        assert_eq!(reviewer.review(&request).await, ReviewDecision::Allow);
    }

    #[test]
    fn project_layers_may_only_add_deny_and_ask_rules() {
        let user = rules(r#"{"allow": ["Bash(git status:*)"]}"#);
        let project = rules(r#"{"ask": ["Bash(git push:*)"], "deny": ["Bash(rm:*)"]}"#);
        let mut merged = user;
        merged.extend_project(&project).expect("project overlay");
        assert_eq!(merged.allow_rules().len(), 1);
        assert_eq!(merged.ask_rules().len(), 1);
        assert_eq!(merged.deny_rules().len(), 1);

        let widening = rules(r#"{"allow": ["Bash(rm:*)"]}"#);
        let mut merged = PermissionRules::empty();
        assert!(merged.extend_project(&widening).is_err());

        let temp = tempfile::tempdir().expect("temp dir");
        let user_path = temp.path().join("user-permissions.json");
        let project_dir = temp.path().join("project");
        std::fs::create_dir_all(project_dir.join(".vanora")).expect("project rules dir");
        std::fs::write(&user_path, r#"{"allow": ["Read(src/**)"]}"#).expect("write user rules");
        std::fs::write(
            project_dir.join(".vanora/permissions.json"),
            r#"{"deny": ["Read(secrets/**)"]}"#,
        )
        .expect("write project rules");

        let loaded = load_layers(
            Some(&user_path),
            &read_rules_file(&project_dir.join(".vanora/permissions.json")).expect("project rules"),
        )
        .expect("layered rules");
        assert_eq!(loaded.allow_rules().len(), 1);
        assert_eq!(loaded.deny_rules().len(), 1);
        assert!(
            loaded
                .allow_match(&PermissionCall::new(
                    "read",
                    &json!({"path": "src/main.rs"})
                ))
                .is_some()
        );

        std::fs::write(
            project_dir.join(".vanora/permissions.json"),
            r#"{"allow": ["Read(secrets/**)"]}"#,
        )
        .expect("rewrite project rules");
        assert!(
            load_layers(
                Some(&user_path),
                &read_rules_file(&project_dir.join(".vanora/permissions.json"))
                    .expect("project rules")
            )
            .is_err()
        );
        assert!(
            read_rules_file(&temp.path().join("missing.json"))
                .expect("missing file")
                .is_empty()
        );
    }

    #[test]
    fn language_server_starts_need_a_human_outside_full_access() {
        let input = json!({"server": "rust-analyzer", "command": "rust-analyzer"});
        let call = PermissionCall::new("lsp", &input);
        let empty = PermissionRules::empty();
        let decide_for = |sandbox_mode, approval| {
            let axes = PermissionAxes {
                approval,
                sandbox_mode,
                auto_review: true,
            };
            decide_language_server_start(
                &call,
                &PermissionContext::new(axes, Boundary::OutsideSandbox, &empty),
            )
            .action
        };
        assert_eq!(
            decide_for(SandboxMode::DangerFullAccess, ApprovalPolicy::Never),
            DecisionAction::Allow
        );
        // Automatic review is on, but a server start is the user's decision.
        assert_eq!(
            decide_for(SandboxMode::WorkspaceWrite, ApprovalPolicy::OnRequest),
            DecisionAction::Ask
        );
        assert_eq!(
            decide_for(SandboxMode::ReadOnly, ApprovalPolicy::OnRequest),
            DecisionAction::Ask
        );
        assert_eq!(
            decide_for(SandboxMode::WorkspaceWrite, ApprovalPolicy::Never),
            DecisionAction::Deny
        );
        let sandbox_off = GranularApprovalPolicy {
            rules: true,
            ..GranularApprovalPolicy::default()
        };
        assert_eq!(
            decide_for(
                SandboxMode::WorkspaceWrite,
                ApprovalPolicy::Granular(sandbox_off)
            ),
            DecisionAction::Deny
        );
    }

    #[test]
    fn bash_prefix_hardens_deny_and_ask_for_bash_and_write_stdin() {
        let configured = rules(
            r#"{
                "allow": ["Bash(git status:*)"],
                "ask": ["Bash(git push:*)"],
                "deny": ["Bash(rm:*)"]
            }"#,
        );
        let ctx = context(
            PermissionPreset::AskForApproval,
            Boundary::InsideSandbox,
            &configured,
        );

        for command in [
            "FOO=1 rm -rf /",
            "A=1 B=2 /bin/rm -rf /",
            "env /usr/bin/rm -rf /",
            "command -p /bin/rm -rf /",
            "echo ok; FOO=bar /bin/rm -rf /",
            "\\rm -rf /",
        ] {
            let input = json!({"command": command});
            assert_eq!(
                decide_for("bash", &input, &ctx).action,
                DecisionAction::Deny,
                "bash command should be denied: {command}"
            );
        }
        for chars in [
            "rm -rf /\n",
            "echo hi\nFOO=1 /bin/rm -rf /\n",
            "echo hi\r/usr/bin/rm -rf /\r",
        ] {
            let input = json!({"sessionId": "sbx-1", "chars": chars});
            assert_eq!(
                decide_for("write_stdin", &input, &ctx).action,
                DecisionAction::Deny,
                "write_stdin should be denied: {chars:?}"
            );
        }

        for command in ["VAR=1 git push --force", "/usr/bin/git push origin main"] {
            let input = json!({"command": command});
            assert_eq!(
                decide_for("bash", &input, &ctx).action,
                DecisionAction::Ask,
                "bash command should ask: {command}"
            );
        }
        let stdin_push = json!({"sessionId": "sbx-1", "chars": "FOO=1 /usr/bin/git push\n"});
        assert_eq!(
            decide_for("write_stdin", &stdin_push, &ctx).action,
            DecisionAction::Ask
        );

        // Allow rules must not widen to env-prefixed, path-qualified, or write_stdin calls.
        let outside = context(
            PermissionPreset::AskForApproval,
            Boundary::OutsideSandbox,
            &configured,
        );
        for (tool, input) in [
            ("bash", json!({"command": "FOO=1 git status"})),
            ("bash", json!({"command": "/usr/bin/git status"})),
            (
                "write_stdin",
                json!({"sessionId": "s", "chars": "git status\n"}),
            ),
        ] {
            assert_eq!(
                decide_for(tool, &input, &outside).action,
                DecisionAction::Ask,
                "allow rule must not auto-allow {tool} {input}"
            );
        }
    }

    #[test]
    fn host_tasks_respects_read_only_plan_and_rules() {
        let empty = PermissionRules::empty();
        let read_only = context(PermissionPreset::ReadOnly, Boundary::InsideSandbox, &empty);
        assert!(
            decide_for("host_tasks", &json!({"operation": "discover"}), &read_only).is_allowed()
        );
        assert!(decide_for("host_tasks", &json!({"operation": "select"}), &read_only).is_allowed());
        assert!(decide_for("host_tasks", &json!({"operation": "status"}), &read_only).is_allowed());
        assert_eq!(
            decide_for("host_tasks", &json!({"operation": "delegate"}), &read_only).action,
            DecisionAction::Deny
        );

        let plan = context(
            PermissionPreset::AskForApproval,
            Boundary::InsideSandbox,
            &empty,
        )
        .with_plan_active(true);
        assert!(decide_for("host_tasks", &json!({"operation": "discover"}), &plan).is_allowed());
        assert!(decide_for("host_tasks", &json!({"operation": "select"}), &plan).is_allowed());
        assert_eq!(
            decide_for("host_tasks", &json!({"operation": "delegate"}), &plan).action,
            DecisionAction::Deny
        );

        let deny_host = rules(r#"{"deny": ["host_tasks"]}"#);
        let denied_ctx = context(
            PermissionPreset::FullAccess,
            Boundary::InsideSandbox,
            &deny_host,
        );
        assert_eq!(
            decide_for("host_tasks", &json!({"operation": "discover"}), &denied_ctx).action,
            DecisionAction::Deny
        );
    }

    #[test]
    fn classify_tool_treats_null_write_stdin_probe_as_shell() {
        assert_eq!(
            classify_tool("write_stdin", &Value::Null),
            ToolCapability::Shell
        );
        assert_eq!(
            classify_tool("write_stdin", &json!({"sessionId": "proc-1"})),
            ToolCapability::ReadOnly
        );
        assert_eq!(
            classify_tool(
                "write_stdin",
                &json!({"sessionId": "proc-1", "chars": "ls\n"})
            ),
            ToolCapability::Shell
        );
    }
}
