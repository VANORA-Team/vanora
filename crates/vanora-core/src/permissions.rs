//! Pure permission policy for tool calls.
//!
//! [`decide`] answers one question: given the session policy, the caller's
//! sandbox boundary, configured rules, session grants, and plan-mode state,
//! should a tool call be allowed, asked about, or denied? A decision performs no
//! I/O and no OS sandboxing; the caller reports the [`Boundary`] it can actually
//! enforce and the policy only reasons about that report.
//!
//! Rule files are the one opt-in filesystem surface:
//! `~/.vanora/permissions.json` for user rules and
//! `<project>/.vanora/permissions.json` for a deny/ask-only project overlay.

use std::{
    fmt, fs,
    path::{Component, Path, PathBuf},
    str::FromStr,
};

use anyhow::{Context, Result, bail, ensure};
use globset::{GlobBuilder, GlobMatcher};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Tool that leaves plan mode; it stays usable while a plan is active.
const EXIT_PLAN_MODE_TOOL: &str = "exit_plan_mode";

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

/// Whether the session may prompt the user before an unconfined call.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalPolicy {
    OnRequest,
    Never,
}

impl ApprovalPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OnRequest => "on-request",
            Self::Never => "never",
        }
    }
}

impl fmt::Display for ApprovalPolicy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for ApprovalPolicy {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match normalize_name(value).as_str() {
            "on-request" | "onrequest" | "ask" => Ok(Self::OnRequest),
            "never" => Ok(Self::Never),
            _ => Err(format!(
                "unknown approval policy {value:?}; expected on-request or never"
            )),
        }
    }
}

/// How file-writing tools are treated inside the workspace.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum EditMode {
    /// Ask before every write, even inside the workspace.
    Ask,
    /// Accept writes inside the workspace without asking.
    AcceptWorkspace,
    /// Deny every write.
    Deny,
    /// Apply the ordinary sandbox and approval policy to writes.
    Allow,
}

impl EditMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::AcceptWorkspace => "accept-workspace",
            Self::Deny => "deny",
            Self::Allow => "allow",
        }
    }
}

impl fmt::Display for EditMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for EditMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match normalize_name(value).as_str() {
            "ask" => Ok(Self::Ask),
            "accept-workspace" | "acceptworkspace" => Ok(Self::AcceptWorkspace),
            "deny" => Ok(Self::Deny),
            "allow" => Ok(Self::Allow),
            _ => Err(format!(
                "unknown edit mode {value:?}; expected ask, accept-workspace, deny, or allow"
            )),
        }
    }
}

fn normalize_name(value: &str) -> String {
    value.trim().to_ascii_lowercase().replace('_', "-")
}

/// Sandbox, approval, and edit policy for one session.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PermissionPolicy {
    pub sandbox: SandboxMode,
    pub approval: ApprovalPolicy,
    pub edit: EditMode,
}

impl PermissionPolicy {
    pub fn from_preset(preset: PermissionPreset) -> Self {
        preset.policy()
    }
}

impl Default for PermissionPolicy {
    fn default() -> Self {
        PermissionPreset::Default.policy()
    }
}

/// Named policy bundles users select from the CLI, settings, or TUI.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionPreset {
    /// Investigate without changing anything: read-only, no approvals, no edits.
    #[serde(alias = "read-only", alias = "readonly")]
    Plan,
    /// Confine writes to the workspace and ask before anything unconfined.
    #[serde(alias = "ask")]
    Default,
    /// Confine writes to the workspace and accept them without asking.
    #[serde(alias = "accept_edits")]
    AcceptEdits,
    /// Confine writes to the workspace and never ask: unconfined calls fail.
    #[serde(alias = "dont_ask", alias = "don't-ask")]
    DontAsk,
    /// Confine writes to the workspace and run everything else without asking.
    Allow,
    /// Run without confinement or approval.
    #[serde(alias = "danger-full-access", alias = "danger")]
    Bypass,
}

impl PermissionPreset {
    /// Every preset, in the order a picker should list them.
    pub const ALL: [Self; 6] = [
        Self::Plan,
        Self::Default,
        Self::AcceptEdits,
        Self::DontAsk,
        Self::Allow,
        Self::Bypass,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Default => "default",
            Self::AcceptEdits => "accept-edits",
            Self::DontAsk => "dont-ask",
            Self::Allow => "allow",
            Self::Bypass => "bypass",
        }
    }

    /// The policy this preset selects.
    pub fn policy(self) -> PermissionPolicy {
        match self {
            Self::Plan => PermissionPolicy {
                sandbox: SandboxMode::ReadOnly,
                approval: ApprovalPolicy::Never,
                edit: EditMode::Deny,
            },
            Self::Default => PermissionPolicy {
                sandbox: SandboxMode::WorkspaceWrite,
                approval: ApprovalPolicy::OnRequest,
                edit: EditMode::Ask,
            },
            Self::AcceptEdits => PermissionPolicy {
                sandbox: SandboxMode::WorkspaceWrite,
                approval: ApprovalPolicy::OnRequest,
                edit: EditMode::AcceptWorkspace,
            },
            Self::DontAsk => PermissionPolicy {
                sandbox: SandboxMode::WorkspaceWrite,
                approval: ApprovalPolicy::Never,
                edit: EditMode::Deny,
            },
            Self::Allow => PermissionPolicy {
                sandbox: SandboxMode::WorkspaceWrite,
                approval: ApprovalPolicy::Never,
                edit: EditMode::Allow,
            },
            Self::Bypass => PermissionPolicy {
                sandbox: SandboxMode::DangerFullAccess,
                approval: ApprovalPolicy::Never,
                edit: EditMode::Allow,
            },
        }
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
            "plan" | "read-only" | "readonly" => Ok(Self::Plan),
            "default" | "ask" => Ok(Self::Default),
            "accept-edits" | "acceptedits" => Ok(Self::AcceptEdits),
            "dont-ask" | "don't-ask" => Ok(Self::DontAsk),
            "allow" => Ok(Self::Allow),
            "bypass" | "danger" | "danger-full-access" => Ok(Self::Bypass),
            _ => Err(format!(
                "unknown permission preset {value:?}; expected plan, default, accept-edits, dont-ask, allow, or bypass"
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
    /// Anything unclassified; treated as the most dangerous capability.
    Other,
}

/// Classify a tool call. Unknown tools fail closed as [`ToolCapability::Other`].
pub fn classify_tool(name: &str, input: &Value) -> ToolCapability {
    let name = name.trim().to_ascii_lowercase();
    match name.as_str() {
        "read" | "grep" | "find" | "ls" | "ask" | "lsp" | "lsp_diagnostics" | "history" => {
            ToolCapability::ReadOnly
        }
        "goal" | "todo" | "exit_plan_mode" => ToolCapability::State,
        "write" | "edit" => ToolCapability::FileWrite,
        "bash" => ToolCapability::Shell,
        "process" => match input_action(input) {
            Some("read" | "status") => ToolCapability::ReadOnly,
            _ => ToolCapability::Shell,
        },
        "subagent" => match input_action(input) {
            Some("list" | "workspaces" | "status" | "wait" | "result") => ToolCapability::ReadOnly,
            _ => ToolCapability::Subagent,
        },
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

/// The action a rule, grant, or decision assigns to a call.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleAction {
    Deny,
    Ask,
    Allow,
}

impl RuleAction {
    fn decision(self, reason: impl Into<String>) -> Decision {
        Decision {
            action: self,
            reason: reason.into(),
        }
    }
}

/// Effective permission for one tool call plus an explanation for prompts and logs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Decision {
    pub action: RuleAction,
    pub reason: String,
}

impl Decision {
    pub fn allow(reason: impl Into<String>) -> Self {
        RuleAction::Allow.decision(reason)
    }

    pub fn ask(reason: impl Into<String>) -> Self {
        RuleAction::Ask.decision(reason)
    }

    pub fn deny(reason: impl Into<String>) -> Self {
        RuleAction::Deny.decision(reason)
    }

    pub fn is_allowed(&self) -> bool {
        self.action == RuleAction::Allow
    }
}

/// A single configured permission rule.
#[derive(Clone, Debug)]
pub enum RuleMatcher {
    /// A whole tool: `read`, `webfetch`.
    Tool(String),
    /// A tokenized command prefix: `Bash(git status:*)`.
    BashPrefix(Vec<String>),
    /// A workspace-relative path pattern for a file tool: `Write(src/**)`.
    Path {
        /// Lowercase file tool name (`read`, `write`, or `edit`).
        tool: String,
        pattern: String,
        glob: GlobMatcher,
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
            return Ok(Self::Tool(text.to_ascii_lowercase()));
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
            "bash" => {
                parse_bash_prefix(argument).with_context(|| format!("permission rule {text:?}"))
            }
            "read" | "write" | "edit" => {
                parse_path_rule(&tool.to_ascii_lowercase(), argument, text)
            }
            "mcp" => parse_mcp_rule(argument).with_context(|| format!("permission rule {text:?}")),
            _ => bail!(
                "permission rule {text:?} names unsupported tool {tool:?}; expected Bash, Read, Write, Edit, or Mcp"
            ),
        }
    }

    /// Whether this matcher selects `call` when evaluated as `action`.
    ///
    /// Bash prefixes only match a compound command when the rule denies or asks;
    /// an allow rule can never cover a command whose simple parts cannot be
    /// proven to be the configured prefix.
    pub fn matches(&self, call: &PermissionCall<'_>, action: RuleAction) -> bool {
        match self {
            Self::Tool(tool) => call.name.eq_ignore_ascii_case(tool),
            Self::BashPrefix(prefix) => {
                call.name.eq_ignore_ascii_case("bash")
                    && call.command().is_some_and(|command| match action {
                        RuleAction::Allow => bash_prefix_matches(prefix, command),
                        RuleAction::Deny | RuleAction::Ask => bash_segment_matches(prefix, command),
                    })
            }
            Self::Path { tool, glob, .. } => {
                call.name.eq_ignore_ascii_case(tool)
                    && call
                        .path()
                        .and_then(normalize_rule_path)
                        .is_some_and(|path| glob.is_match(&path))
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
            Self::Path { tool, pattern, .. } => {
                write!(formatter, "{}({pattern})", title_case_tool(tool))
            }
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

fn parse_bash_prefix(argument: &str) -> Result<RuleMatcher> {
    let prefix = argument.strip_suffix(":*").unwrap_or(argument).trim();
    ensure!(!prefix.is_empty(), "bash rule needs a command prefix");
    ensure!(
        !prefix.contains("$(")
            && !prefix
                .chars()
                .any(|character| SHELL_BOUNDARY_CHARACTERS.contains(&character)),
        "bash rule prefix {prefix:?} cannot contain shell operators"
    );
    let tokens = prefix
        .split_whitespace()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    ensure!(!tokens.is_empty(), "bash rule needs a command prefix");
    Ok(RuleMatcher::BashPrefix(tokens))
}

fn parse_path_rule(tool: &str, argument: &str, text: &str) -> Result<RuleMatcher> {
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
/// replaced by `_` (`crate::mcp` builds them this way), so rule parts are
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

fn tokens_match(tokens: &[&str], prefix: &[String]) -> bool {
    tokens.len() >= prefix.len()
        && prefix
            .iter()
            .zip(tokens)
            .all(|(expected, token)| expected == token)
}

/// An allow prefix only covers one simple command.
fn bash_prefix_matches(prefix: &[String], command: &str) -> bool {
    !bash_is_compound(command) && tokens_match(&bash_tokens(command), prefix)
}

/// Deny and ask rules also cover any simple command inside a compound command,
/// so `ls; rm -rf ~` still matches `Bash(rm:*)`.
fn bash_segment_matches(prefix: &[String], command: &str) -> bool {
    if !bash_is_compound(command) {
        return bash_prefix_matches(prefix, command);
    }
    command.split(SHELL_BOUNDARY_CHARACTERS).any(|segment| {
        let tokens = bash_tokens(segment);
        !tokens.is_empty() && tokens_match(&tokens, prefix)
    })
}

/// Normalize a workspace-relative path for glob matching. Absolute paths and
/// paths containing `..` return `None`, so they never match a path rule.
fn normalize_rule_path(raw: &str) -> Option<String> {
    if raw.trim().is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for component in Path::new(raw.trim()).components() {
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
    let components = path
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
            let target = match key.as_str() {
                "allow" => &mut rules.allow,
                "ask" => &mut rules.ask,
                "deny" => &mut rules.deny,
                other => {
                    bail!("unknown permission rule list {other:?}; expected allow, ask, or deny")
                }
            };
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
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|home| !home.is_empty())
        .map(|home| PathBuf::from(home).join(".vanora").join("permissions.json"))
}

/// An approval the user made for one matcher during this session.
///
/// Grants live only in memory; nothing about them is persisted.
#[derive(Clone, Debug)]
pub struct SessionGrant {
    pub matcher: RuleMatcher,
    pub action: RuleAction,
}

impl SessionGrant {
    pub fn new(matcher: RuleMatcher, action: RuleAction) -> Self {
        Self { matcher, action }
    }

    pub fn allow(matcher: RuleMatcher) -> Self {
        Self::new(matcher, RuleAction::Allow)
    }

    pub fn matches(&self, call: &PermissionCall<'_>) -> bool {
        self.matcher.matches(call, self.action)
    }
}

/// Plan-mode bookkeeping for one session.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PlanState {
    active: bool,
    plan: Option<String>,
    previous_policy: Option<PermissionPolicy>,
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

    pub fn previous_policy(&self) -> Option<PermissionPolicy> {
        self.previous_policy
    }

    /// Enter plan mode with no plan text yet, remembering the policy to
    /// restore later. The submitted plan arrives through [`Self::set_plan`].
    pub fn activate(&mut self, policy: &mut PermissionPolicy) {
        if !self.active {
            self.previous_policy = Some(*policy);
            self.plan = None;
            self.active = true;
        }
        *policy = PermissionPreset::Plan.policy();
    }

    /// Enter plan mode with the plan text already known.
    pub fn activate_with_plan(&mut self, policy: &mut PermissionPolicy, plan: impl Into<String>) {
        self.activate(policy);
        self.set_plan(plan);
    }

    /// Record the plan text for the active plan.
    pub fn set_plan(&mut self, plan: impl Into<String>) {
        if self.active {
            self.plan = Some(plan.into());
        }
    }

    /// Leave plan mode and restore the policy that was active before.
    pub fn deactivate(&mut self, policy: &mut PermissionPolicy) {
        if let Some(previous) = self.previous_policy.take() {
            *policy = previous;
        }
        self.active = false;
        self.plan = None;
    }
}

/// Session inputs to [`decide`].
#[derive(Clone, Copy, Debug)]
pub struct PermissionContext<'a> {
    pub policy: PermissionPolicy,
    pub boundary: Boundary,
    pub rules: &'a PermissionRules,
    pub grants: &'a [SessionGrant],
    pub plan_active: bool,
}

/// Everything the tool gate needs to know about one session's permissions.
///
/// `sandbox_active` reports whether commands are actually confined; the policy
/// alone is not evidence of a working sandbox.
#[derive(Clone, Debug)]
pub struct SessionPermissions {
    pub policy: PermissionPolicy,
    pub plan: PlanState,
    pub rules: PermissionRules,
    pub sandbox_active: bool,
}

impl SessionPermissions {
    pub fn new(policy: PermissionPolicy, rules: PermissionRules, sandbox_active: bool) -> Self {
        Self {
            policy,
            plan: PlanState::default(),
            rules,
            sandbox_active,
        }
    }
}

impl<'a> PermissionContext<'a> {
    pub fn new(policy: PermissionPolicy, boundary: Boundary, rules: &'a PermissionRules) -> Self {
        Self {
            policy,
            boundary,
            rules,
            grants: &[],
            plan_active: false,
        }
    }

    pub fn with_grants(mut self, grants: &'a [SessionGrant]) -> Self {
        self.grants = grants;
        self
    }

    pub fn with_plan_active(mut self, plan_active: bool) -> Self {
        self.plan_active = plan_active;
        self
    }
}

/// Decide one call.
///
/// The checks run in this order:
///
/// 1. Protected paths (`.git` anywhere, a `.env` file name) and a
///    [`Boundary::ProtectedPath`] report are denied outright; no rule or grant
///    reopens them.
/// 2. Deny rules.
/// 3. Plan mode: `exit_plan_mode`, read-only tools, and state tools stay
///    available; everything else is denied.
/// 4. Ask rules, which force an approval.
/// 5. Read-only and state tools, which are allowed.
/// 6. Hard policy denials: a read-only sandbox, or an edit policy that denies
///    writes. These come before grants so an earlier approval cannot widen the
///    declared policy.
/// 7. Session grants, which record that the user already approved that exact
///    matcher.
/// 8. The rest of the edit mode for file writes: ask, or accept inside the
///    workspace.
/// 9. Allow rules.
/// 10. The sandbox and approval policy. Inside a usable sandbox the call is
///     allowed. Outside the sandbox (or with an unavailable sandbox) the policy
///     decides: workspace-write denies without approvals and asks when
///     approvals are available, and full access allows without approvals and
///     asks with them. A read-only sandbox never reaches this step; it denies
///     everything except read-only and state tools.
pub fn decide(call: &PermissionCall<'_>, context: &PermissionContext<'_>) -> Decision {
    let capability = classify_tool(call.name, call.input);
    let policy = context.policy;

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

    if let Some(rule) = context.rules.deny_match(call) {
        return Decision::deny(format!("denied by permission rule {rule}"));
    }

    if context.plan_active {
        if call.name.eq_ignore_ascii_case(EXIT_PLAN_MODE_TOOL) {
            return Decision::allow("plan mode may be left with exit_plan_mode");
        }
        if !matches!(capability, ToolCapability::ReadOnly | ToolCapability::State) {
            return Decision::deny("plan mode only allows read-only and state tools");
        }
    }

    if let Some(rule) = context.rules.ask_match(call) {
        return Decision::ask(format!("permission rule {rule} requires approval"));
    }

    if matches!(capability, ToolCapability::ReadOnly | ToolCapability::State) {
        return Decision::allow("read-only tool");
    }

    // Hard policy denials come before grants: an approval recorded earlier in
    // the session cannot widen the sandbox or the edit policy.
    if policy.sandbox == SandboxMode::ReadOnly {
        return Decision::deny("read-only sandbox blocks this tool");
    }
    if capability == ToolCapability::FileWrite && policy.edit == EditMode::Deny {
        return Decision::deny("edits are denied by the edit policy");
    }

    if let Some(grant) = context.grants.iter().find(|grant| grant.matches(call)) {
        return grant.action.decision(format!(
            "already approved for this session by {}",
            grant.matcher
        ));
    }

    if capability == ToolCapability::FileWrite {
        match policy.edit {
            EditMode::Ask => return Decision::ask("edits require approval"),
            EditMode::AcceptWorkspace => {
                if context.boundary == Boundary::InsideSandbox {
                    return Decision::allow("workspace edit accepted by the edit policy");
                }
            }
            EditMode::Deny | EditMode::Allow => {}
        }
    }

    if let Some(rule) = context.rules.allow_match(call) {
        return Decision::allow(format!("allowed by permission rule {rule}"));
    }

    if context.boundary == Boundary::InsideSandbox {
        return Decision::allow("inside the session sandbox");
    }

    match policy.sandbox {
        SandboxMode::ReadOnly => Decision::deny("read-only sandbox blocks this tool"),
        SandboxMode::WorkspaceWrite => match policy.approval {
            ApprovalPolicy::Never => {
                Decision::deny("outside the sandbox and approvals are disabled")
            }
            ApprovalPolicy::OnRequest => Decision::ask("outside the sandbox"),
        },
        SandboxMode::DangerFullAccess => match policy.approval {
            ApprovalPolicy::Never => Decision::allow("full access without approvals"),
            ApprovalPolicy::OnRequest => Decision::ask("outside the sandbox"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rules(text: &str) -> PermissionRules {
        PermissionRules::from_json(text).expect("valid permission rules")
    }

    fn context<'a>(
        policy: PermissionPolicy,
        boundary: Boundary,
        rules: &'a PermissionRules,
    ) -> PermissionContext<'a> {
        PermissionContext::new(policy, boundary, rules)
    }

    fn decide_for(name: &str, input: &Value, context: &PermissionContext<'_>) -> Decision {
        decide(&PermissionCall::new(name, input), context)
    }

    fn write_call(path: &str) -> Value {
        json!({"path": path, "content": ""})
    }

    #[test]
    fn presets_map_to_policy() {
        let expected = [
            (
                PermissionPreset::Plan,
                SandboxMode::ReadOnly,
                ApprovalPolicy::Never,
                EditMode::Deny,
            ),
            (
                PermissionPreset::Default,
                SandboxMode::WorkspaceWrite,
                ApprovalPolicy::OnRequest,
                EditMode::Ask,
            ),
            (
                PermissionPreset::AcceptEdits,
                SandboxMode::WorkspaceWrite,
                ApprovalPolicy::OnRequest,
                EditMode::AcceptWorkspace,
            ),
            (
                PermissionPreset::DontAsk,
                SandboxMode::WorkspaceWrite,
                ApprovalPolicy::Never,
                EditMode::Deny,
            ),
            (
                PermissionPreset::Allow,
                SandboxMode::WorkspaceWrite,
                ApprovalPolicy::Never,
                EditMode::Allow,
            ),
            (
                PermissionPreset::Bypass,
                SandboxMode::DangerFullAccess,
                ApprovalPolicy::Never,
                EditMode::Allow,
            ),
        ];
        assert_eq!(expected.len(), PermissionPreset::ALL.len());
        for (preset, sandbox, approval, edit) in expected {
            assert_eq!(
                preset.policy(),
                PermissionPolicy {
                    sandbox,
                    approval,
                    edit
                },
                "preset {preset}"
            );
        }
        assert_eq!(
            PermissionPolicy::default(),
            PermissionPreset::Default.policy()
        );
    }

    #[test]
    fn presets_round_trip_through_text_and_json() {
        for preset in PermissionPreset::ALL {
            assert_eq!(preset.to_string().parse::<PermissionPreset>(), Ok(preset));
        }
        assert_eq!(
            "plan".parse::<PermissionPreset>(),
            Ok(PermissionPreset::Plan)
        );
        assert_eq!(
            "read-only".parse::<PermissionPreset>(),
            Ok(PermissionPreset::Plan)
        );
        assert_eq!(
            "read_only".parse::<PermissionPreset>(),
            Ok(PermissionPreset::Plan)
        );
        assert_eq!(
            "ask".parse::<PermissionPreset>(),
            Ok(PermissionPreset::Default)
        );
        assert_eq!(
            "accept_edits".parse::<PermissionPreset>(),
            Ok(PermissionPreset::AcceptEdits)
        );
        assert_eq!(
            "dont-ask".parse::<PermissionPreset>(),
            Ok(PermissionPreset::DontAsk)
        );
        assert_eq!(
            "danger-full-access".parse::<PermissionPreset>(),
            Ok(PermissionPreset::Bypass)
        );
        assert!("wat".parse::<PermissionPreset>().is_err());

        assert_eq!(
            serde_json::to_string(&PermissionPreset::AcceptEdits).unwrap(),
            "\"accept-edits\""
        );
        assert_eq!(
            serde_json::from_str::<PermissionPreset>("\"dont-ask\"").unwrap(),
            PermissionPreset::DontAsk
        );
        assert_eq!(
            serde_json::from_str::<PermissionPreset>("\"read-only\"").unwrap(),
            PermissionPreset::Plan
        );
        let policy = PermissionPolicy {
            sandbox: SandboxMode::WorkspaceWrite,
            approval: ApprovalPolicy::OnRequest,
            edit: EditMode::AcceptWorkspace,
        };
        assert_eq!(
            serde_json::to_string(&policy).unwrap(),
            "{\"sandbox\":\"workspace-write\",\"approval\":\"on-request\",\"edit\":\"accept-workspace\"}"
        );
        assert_eq!(
            serde_json::from_str::<PermissionPolicy>(
                "{\"sandbox\":\"read-only\",\"approval\":\"never\",\"edit\":\"deny\"}"
            )
            .unwrap(),
            PermissionPreset::Plan.policy()
        );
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
    fn rule_display_round_trips() {
        for text in [
            "Bash(git status:*)",
            "Read(src/**)",
            "Mcp(github/create)",
            "todo",
        ] {
            let matcher = RuleMatcher::parse(text).expect("rule");
            assert_eq!(matcher.to_string(), text);
        }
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
        let policy = PermissionPreset::Allow.policy();
        let ctx = context(policy, Boundary::OutsideSandbox, &all);
        assert_eq!(decide_for("bash", &call, &ctx).action, RuleAction::Deny);

        let ask_and_allow = rules(
            r#"{
                "allow": ["Bash(git status:*)"],
                "ask": ["Bash(git status:*)"]
            }"#,
        );
        let ctx = context(policy, Boundary::OutsideSandbox, &ask_and_allow);
        assert_eq!(decide_for("bash", &call, &ctx).action, RuleAction::Ask);

        let allow_only = rules(r#"{"allow": ["Bash(git status:*)"]}"#);
        let ctx = context(policy, Boundary::OutsideSandbox, &allow_only);
        let decision = decide_for("bash", &call, &ctx);
        assert_eq!(decision.action, RuleAction::Allow);
        assert!(decision.reason.contains("Bash(git status:*)"));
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
        let policy = PermissionPreset::Default.policy();
        let ctx = context(policy, Boundary::InsideSandbox, &rules);

        let chained = json!({"command": "git status; ls"});
        let call = PermissionCall::new("bash", &chained);
        assert!(rules.allow_match(&call).is_none());
        assert_eq!(decide(&call, &ctx).action, RuleAction::Allow);

        let destructive = json!({"command": "ls; rm -rf /"});
        let call = PermissionCall::new("bash", &destructive);
        assert!(rules.allow_match(&call).is_none());
        assert_eq!(decide(&call, &ctx).action, RuleAction::Deny);

        let substituted = json!({"command": "echo $(rm -rf /)"});
        let call = PermissionCall::new("bash", &substituted);
        assert!(rules.allow_match(&call).is_none());
        assert_eq!(decide(&call, &ctx).action, RuleAction::Deny);

        let pushed = json!({"command": "ls && git push --force"});
        let call = PermissionCall::new("bash", &pushed);
        assert!(rules.ask_match(&call).is_some());
        assert_eq!(decide(&call, &ctx).action, RuleAction::Ask);

        let plain = json!({"command": "git status --short"});
        let call = PermissionCall::new("bash", &plain);
        assert!(rules.allow_match(&call).is_some());
    }

    #[test]
    fn path_rules_match_workspace_relative_paths_only() {
        let rules = rules(r#"{"allow": ["Write(src/**)"]}"#);
        for path in ["src/main.rs", "src/nested/deep.rs", "./src/main.rs"] {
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
    }

    #[test]
    fn protected_paths_are_denied_even_when_allowed_by_rules() {
        let rules = rules(r#"{"allow": ["Read(.env)", "Write(.git/**)", "Edit(.env)"]}"#);
        let policy = PermissionPreset::Bypass.policy();
        let ctx = context(policy, Boundary::InsideSandbox, &rules);

        assert_eq!(
            decide_for("read", &json!({"path": ".env"}), &ctx).action,
            RuleAction::Deny
        );
        assert_eq!(
            decide_for("write", &write_call(".git/config"), &ctx).action,
            RuleAction::Deny
        );
        assert_eq!(
            decide_for("edit", &write_call("nested/.env"), &ctx).action,
            RuleAction::Deny
        );
        assert!(
            decide_for("read", &json!({"path": "src/.envrc"}), &ctx).is_allowed(),
            "only .env itself is protected"
        );

        let protected_boundary = context(policy, Boundary::ProtectedPath, &rules);
        assert_eq!(
            decide_for("read", &json!({"path": "README.md"}), &protected_boundary).action,
            RuleAction::Deny
        );
        assert!(is_protected_path(Path::new("/repo/.git/HEAD")));
        assert!(is_protected_path(Path::new(".env")));
        assert!(!is_protected_path(Path::new("src/env.rs")));
    }

    #[test]
    fn plan_mode_gates_every_capability_except_read_and_state() {
        let no_rules = PermissionRules::empty();
        let policy = PermissionPreset::Plan.policy();
        let ctx = context(policy, Boundary::InsideSandbox, &no_rules).with_plan_active(true);

        assert!(decide_for("read", &json!({"path": "src/main.rs"}), &ctx).is_allowed());
        assert!(decide_for("grep", &json!({"pattern": "x", "path": "."}), &ctx).is_allowed());
        assert!(decide_for("todo", &json!({"action": "list"}), &ctx).is_allowed());
        assert!(decide_for("exit_plan_mode", &json!({}), &ctx).is_allowed());

        for (name, input) in [
            ("write", write_call("src/main.rs")),
            ("edit", json!({"path": "src/main.rs", "edits": []})),
            ("bash", json!({"command": "ls"})),
            ("subagent", json!({"action": "start"})),
            ("mcp__github__create_issue", json!({})),
            ("codemode", json!({"code": "1"})),
        ] {
            assert_eq!(
                decide_for(name, &input, &ctx).action,
                RuleAction::Deny,
                "{name}"
            );
        }

        let deny_read = rules(r#"{"deny": ["read"]}"#);
        let ctx = context(policy, Boundary::InsideSandbox, &deny_read).with_plan_active(true);
        assert_eq!(
            decide_for("read", &json!({"path": "src/main.rs"}), &ctx).action,
            RuleAction::Deny
        );
    }

    #[test]
    fn plan_state_restores_the_previous_policy() {
        let mut policy = PermissionPreset::AcceptEdits.policy();
        let mut state = PlanState::new();
        assert!(!state.is_active());
        assert_eq!(state.plan(), None);

        state.activate(&mut policy);
        assert!(state.is_active());
        assert_eq!(state.plan(), None, "plan mode may start without text");
        assert_eq!(policy, PermissionPreset::Plan.policy());
        assert_eq!(
            state.previous_policy(),
            Some(PermissionPreset::AcceptEdits.policy())
        );

        state.set_plan("investigate the bug");
        assert_eq!(state.plan(), Some("investigate the bug"));

        state.activate(&mut policy);
        assert_eq!(
            state.plan(),
            Some("investigate the bug"),
            "re-entering plan mode keeps submitted text"
        );

        state.deactivate(&mut policy);
        assert_eq!(state.plan(), None);
        state.activate_with_plan(&mut policy, "narrow the plan");
        assert_eq!(state.plan(), Some("narrow the plan"));

        state.deactivate(&mut policy);
        assert!(!state.is_active());
        assert_eq!(state.plan(), None);
        assert_eq!(policy, PermissionPreset::AcceptEdits.policy());
        assert_eq!(state.previous_policy(), None);
    }

    #[test]
    fn full_access_without_approvals_allows_outside_calls() {
        let rules = PermissionRules::empty();
        let bypass = context(
            PermissionPreset::Bypass.policy(),
            Boundary::OutsideSandbox,
            &rules,
        );
        assert!(decide_for("bash", &json!({"command": "make"}), &bypass).is_allowed());
        assert!(decide_for("write", &write_call("/tmp/x"), &bypass).is_allowed());

        let full_access_on_request = context(
            PermissionPolicy {
                sandbox: SandboxMode::DangerFullAccess,
                approval: ApprovalPolicy::OnRequest,
                edit: EditMode::Allow,
            },
            Boundary::OutsideSandbox,
            &rules,
        );
        assert_eq!(
            decide_for("bash", &json!({"command": "make"}), &full_access_on_request).action,
            RuleAction::Ask
        );

        let workspace_never = context(
            PermissionPreset::Allow.policy(),
            Boundary::OutsideSandbox,
            &rules,
        );
        assert_eq!(
            decide_for("bash", &json!({"command": "make"}), &workspace_never).action,
            RuleAction::Deny
        );

        let workspace_on_request = context(
            PermissionPreset::Default.policy(),
            Boundary::OutsideSandbox,
            &rules,
        );
        assert_eq!(
            decide_for("bash", &json!({"command": "make"}), &workspace_on_request).action,
            RuleAction::Ask
        );

        let read_only = context(
            PermissionPreset::Plan.policy(),
            Boundary::OutsideSandbox,
            &rules,
        );
        assert_eq!(
            decide_for("bash", &json!({"command": "make"}), &read_only).action,
            RuleAction::Deny
        );
        assert_eq!(
            decide_for(
                "bash",
                &json!({"command": "make"}),
                &context(
                    PermissionPreset::Plan.policy(),
                    Boundary::SandboxUnavailable,
                    &rules
                )
            )
            .action,
            RuleAction::Deny
        );
    }

    #[test]
    fn edit_mode_governs_workspace_writes() {
        let rules = PermissionRules::empty();
        let write = write_call("src/main.rs");

        let denied = context(
            PermissionPolicy {
                sandbox: SandboxMode::WorkspaceWrite,
                approval: ApprovalPolicy::OnRequest,
                edit: EditMode::Deny,
            },
            Boundary::InsideSandbox,
            &rules,
        );
        assert_eq!(
            decide_for("write", &write, &denied).action,
            RuleAction::Deny
        );
        assert!(decide_for("bash", &json!({"command": "make"}), &denied).is_allowed());

        let asked = context(
            PermissionPreset::Default.policy(),
            Boundary::InsideSandbox,
            &rules,
        );
        assert_eq!(decide_for("write", &write, &asked).action, RuleAction::Ask);

        let accepted = context(
            PermissionPreset::AcceptEdits.policy(),
            Boundary::InsideSandbox,
            &rules,
        );
        assert!(decide_for("write", &write, &accepted).is_allowed());
        let accepted_outside = context(
            PermissionPreset::AcceptEdits.policy(),
            Boundary::OutsideSandbox,
            &rules,
        );
        assert_eq!(
            decide_for("write", &write, &accepted_outside).action,
            RuleAction::Ask
        );

        let allowed = context(
            PermissionPreset::Allow.policy(),
            Boundary::InsideSandbox,
            &rules,
        );
        assert!(decide_for("write", &write, &allowed).is_allowed());
    }

    #[test]
    fn session_grants_allow_exact_matchers_without_reopening_denials() {
        let rules = rules(r#"{"deny": ["Bash(git push:*)"]}"#);
        let grants = [
            SessionGrant::allow(RuleMatcher::parse("Write(src/**)").unwrap()),
            SessionGrant::allow(RuleMatcher::parse("Bash(git status:*)").unwrap()),
            SessionGrant::allow(RuleMatcher::parse("Bash(git push:*)").unwrap()),
        ];
        let policy = PermissionPreset::Default.policy();
        let ctx = context(policy, Boundary::OutsideSandbox, &rules).with_grants(&grants);

        let write = decide_for("write", &write_call("src/main.rs"), &ctx);
        assert_eq!(write.action, RuleAction::Allow);
        assert!(write.reason.contains("Write(src/**)"));

        assert_eq!(
            decide_for("bash", &json!({"command": "git status"}), &ctx).action,
            RuleAction::Allow
        );
        assert_eq!(
            decide_for("bash", &json!({"command": "git push"}), &ctx).action,
            RuleAction::Deny
        );
        assert_eq!(
            decide_for("write", &write_call("docs/readme.md"), &ctx).action,
            RuleAction::Ask
        );
        assert_eq!(
            decide_for(
                "write",
                &write_call("src/main.rs"),
                &context(policy, Boundary::OutsideSandbox, &rules)
            )
            .action,
            RuleAction::Ask,
            "grants are scoped to the context that carries them"
        );
    }

    #[test]
    fn grants_do_not_bypass_ask_rules_or_hard_policy_denials() {
        let grants = [
            SessionGrant::allow(RuleMatcher::parse("Edit(src/**)").unwrap()),
            SessionGrant::allow(RuleMatcher::parse("Bash(git status:*)").unwrap()),
        ];

        let ask_rules = rules(r#"{"ask": ["Edit(src/**)"]}"#);
        let ctx = context(
            PermissionPreset::Allow.policy(),
            Boundary::InsideSandbox,
            &ask_rules,
        )
        .with_grants(&grants);
        assert_eq!(
            decide_for("edit", &write_call("src/main.rs"), &ctx).action,
            RuleAction::Ask,
            "an ask rule outranks a session grant"
        );

        let read_only_policy = PermissionPolicy {
            sandbox: SandboxMode::ReadOnly,
            approval: ApprovalPolicy::OnRequest,
            edit: EditMode::Allow,
        };
        let no_rules = PermissionRules::empty();
        let ctx =
            context(read_only_policy, Boundary::InsideSandbox, &no_rules).with_grants(&grants);
        assert_eq!(
            decide_for("bash", &json!({"command": "git status"}), &ctx).action,
            RuleAction::Deny,
            "a read-only sandbox outranks a session grant"
        );

        let deny_edits_policy = PermissionPolicy {
            sandbox: SandboxMode::WorkspaceWrite,
            approval: ApprovalPolicy::OnRequest,
            edit: EditMode::Deny,
        };
        let ctx =
            context(deny_edits_policy, Boundary::InsideSandbox, &no_rules).with_grants(&grants);
        assert_eq!(
            decide_for("edit", &write_call("src/main.rs"), &ctx).action,
            RuleAction::Deny,
            "a denying edit policy outranks a session grant"
        );

        let ctx = context(
            PermissionPreset::Allow.policy(),
            Boundary::InsideSandbox,
            &no_rules,
        )
        .with_grants(&grants);
        assert_eq!(
            decide_for("bash", &json!({"command": "git status"}), &ctx).action,
            RuleAction::Allow,
            "a grant still approves a call no hard check denies"
        );
    }

    #[test]
    fn read_only_tools_need_no_policy_and_unavailable_sandboxes_fail_closed() {
        let rules = PermissionRules::empty();
        let ctx = context(
            PermissionPreset::Plan.policy(),
            Boundary::SandboxUnavailable,
            &rules,
        );
        assert!(decide_for("read", &json!({"path": "src/main.rs"}), &ctx).is_allowed());
        assert!(decide_for("process", &json!({"action": "read"}), &ctx).is_allowed());
        assert_eq!(
            decide_for("bash", &json!({"command": "ls"}), &ctx).action,
            RuleAction::Deny
        );

        let inside_read_only = context(
            PermissionPreset::Plan.policy(),
            Boundary::InsideSandbox,
            &rules,
        );
        assert_eq!(
            decide_for("write", &write_call("src/main.rs"), &inside_read_only).action,
            RuleAction::Deny
        );

        let unavailable_on_request = context(
            PermissionPolicy {
                sandbox: SandboxMode::WorkspaceWrite,
                approval: ApprovalPolicy::OnRequest,
                edit: EditMode::Allow,
            },
            Boundary::SandboxUnavailable,
            &rules,
        );
        assert_eq!(
            decide_for("bash", &json!({"command": "make"}), &unavailable_on_request).action,
            RuleAction::Ask
        );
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
}
