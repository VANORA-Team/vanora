//! Request-visible tool definitions and deferred tool discovery.

use std::{borrow::Cow, collections::HashSet, path::Path};

use anyhow::{Context, Result};
use serde_json::Value;

use crate::runtime::{
    CodeModeMode, ToolWorkspace,
    mcp::McpClientManager,
    model::{Message, ToolCall, ToolSpec},
    permissions::SessionPermissions,
    plugins::PluginManager,
    sandbox::resources::AccessReview,
    tools,
};

#[cfg(test)]
pub(crate) fn current_model_tool_specs(
    messages: &[Message],
    mcp: &McpClientManager,
    plugins: Option<&PluginManager>,
    allowed_tools: Option<&HashSet<String>>,
    codemode_mode: CodeModeMode,
    codemode_inline_budget: Option<usize>,
    session_search_enabled: bool,
) -> Result<Vec<crate::runtime::model::ToolSpec>> {
    let catalog = ModelToolCatalog::new(
        mcp,
        plugins,
        allowed_tools,
        codemode_mode,
        session_search_enabled,
        false,
        // A helper for tests that do not model a specific agent's editing tools.
        EditToolPreference::Replacements,
    )?;
    Ok(catalog.visible(messages, mcp, codemode_inline_budget).specs)
}

/// Which file-editing tool a session's model is offered.
///
/// The Codex models were trained on the Codex patch format, so they are offered
/// `apply_patch`. Every other model keeps the exact-text `edit` and `write`
/// tools. Whether a model can use OpenAI's grammar form is a separate provider
/// question: an unsupported provider sends the same tool as a plain function.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum EditToolPreference {
    ApplyPatch,
    Replacements,
}

impl EditToolPreference {
    /// Prefer the patch tool for the Codex and GPT-5 families.
    ///
    /// Catalog metadata decides for renamed and custom models; the id
    /// heuristic only covers bundled records that carry no metadata.
    pub(crate) fn for_model(model: &str, compat: Option<&Value>) -> Self {
        if let Some(apply_patch) = compat.and_then(|compat| compat.get("applyPatch")) {
            return if apply_patch == &Value::Bool(true) {
                Self::ApplyPatch
            } else {
                Self::Replacements
            };
        }
        let id = model
            .rsplit('/')
            .next()
            .unwrap_or(model)
            .trim()
            .to_ascii_lowercase();
        if patch_trained_family(&id) {
            Self::ApplyPatch
        } else {
            Self::Replacements
        }
    }
}

/// Whether a lowercase model id names a family trained on the patch format.
///
/// `gpt-5`, `gpt-5.3-codex` and `gpt-6.3-astra` are trained families; a version
/// prefix only counts when the id ends there or continues with a separator, so
/// a hypothetical `gpt-50` stays out.
fn patch_trained_family(id: &str) -> bool {
    let Some(version) = id.strip_prefix("gpt-") else {
        return id.starts_with("codex");
    };
    ["5", "6"].iter().any(|major| {
        version.strip_prefix(major).is_some_and(|rest| {
            rest.chars()
                .next()
                .is_none_or(|next| matches!(next, '.' | '-' | '_'))
        })
    })
}

const COORDINATION_TOOLS: &[&str] = &[
    "agent",
    "workflow",
    "team_session_list",
    "team_session_create",
    "team_task_create",
    "team_task_update",
    "team_task_claim",
    "team_task_list",
];

/// The two parts of a request's tool catalog are built from the same visibility rules.
pub(crate) struct RequestTools {
    pub(crate) specs: Vec<ToolSpec>,
    pub(super) codemode_prompt: String,
    deferred_coordination: Vec<&'static str>,
    codemode_shell_permissions: Option<Vec<Value>>,
}

impl RequestTools {
    /// Whether the model can run commands, directly or only through scripts.
    pub(crate) fn offers_shell(&self) -> bool {
        self.specs.iter().any(|tool| tool.name == "bash")
            || (self.codemode_shell_permissions.is_some()
                && self.specs.iter().any(|tool| tool.name == "codemode"))
    }

    pub(super) fn offers_shell_approval(&self, mode: &str) -> bool {
        let modes = shell_permission_modes(&self.specs).or_else(|| {
            if self.specs.iter().any(|tool| tool.name == "codemode") {
                self.codemode_shell_permissions.as_deref()
            } else {
                None
            }
        });
        modes.is_some_and(|modes| modes.iter().any(|value| value.as_str() == Some(mode)))
    }

    /// Check the final turn mask, including whether discovery is still available.
    pub(super) fn offers_coordination(&self, name: &str) -> bool {
        self.specs.iter().any(|tool| tool.name == name)
            || (self.deferred_coordination.contains(&name)
                && self.specs.iter().any(|tool| tool.name == "tool_search"))
    }
}

fn shell_permission_modes(specs: &[ToolSpec]) -> Option<&[Value]> {
    let shell = specs.iter().find(|tool| tool.name == "bash")?;
    shell.input_schema["properties"]["sandboxPermissions"]["enum"]
        .as_array()
        .map(Vec::as_slice)
}

/// Exposure changes the request only. Dispatch still enforces the advertised set and permissions.
#[derive(Clone)]
pub(crate) struct ModelToolCatalog {
    pub(super) direct: Vec<crate::runtime::model::ToolSpec>,
    pub(super) deferred: Vec<crate::runtime::model::ToolSpec>,
    compact: bool,
    codemode_mode: CodeModeMode,
    codemode_tools: Vec<ToolSpec>,
    pending_namespaces: Vec<String>,
    pending_search: bool,
    search_snapshot_len: usize,
}

impl ModelToolCatalog {
    pub(crate) fn new(
        mcp: &McpClientManager,
        plugins: Option<&PluginManager>,
        allowed_tools: Option<&HashSet<String>>,
        codemode_mode: CodeModeMode,
        session_search_enabled: bool,
        compact: bool,
        edit_tool: EditToolPreference,
    ) -> Result<Self> {
        let definitions =
            tools::definitions_for_with_plugins(allowed_tools, plugins, session_search_enabled)?;
        let scripts_only = codemode_mode == CodeModeMode::Only
            && definitions.iter().any(|tool| tool.name == "codemode");
        let compact = compact && allowed_tools.is_none() && !scripts_only;
        let codemode_tools = if definitions.iter().any(|tool| tool.name == "codemode") {
            definitions
                .iter()
                .chain(mcp.definitions())
                .filter(|tool| {
                    tools::is_codemode_tool(&tool.name)
                        && allowed_tools.is_none_or(|allowed| allowed.contains(&tool.name))
                })
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        let mut catalog = Self {
            direct: Vec::new(),
            deferred: Vec::new(),
            compact,
            codemode_mode,
            codemode_tools,
            pending_namespaces: mcp.pending_namespaces(allowed_tools),
            pending_search: !scripts_only && allowed_tools.is_none() && mcp.pending_deferred(),
            search_snapshot_len: mcp.definitions().len(),
        };
        let mut search = None;
        let mut bridge = None;
        // The model's preference decides the default, and an explicit tool list
        // decides for itself: a session that names the patch tool gets it.
        let patch_tool = edit_tool == EditToolPreference::ApplyPatch
            || allowed_tools.is_some_and(|allowed| allowed.contains(tools::APPLY_PATCH_TOOL_NAME));
        for tool in definitions {
            match tool.name.as_str() {
                "tool_search" => search = Some(tool),
                "tool_call" => bridge = Some(tool),
                crate::runtime::html_preview::TOOL_NAME => {}
                // Keep write_stdin and ps stable so active shell sessions never alter the prefix.
                // `goal` starts deferred in compact mode and is promoted while active.
                "write_stdin" | "ps" => catalog.direct.push(tool),
                // A model that was not trained on the patch format keeps the
                // exact-text tools only; the tool stays out of the catalog
                // entirely rather than being hidden at serialization time.
                name if name == tools::APPLY_PATCH_TOOL_NAME => {
                    if patch_tool {
                        catalog.direct.push(tool);
                    }
                }
                "read" | "bash" | "edit" | "write" | "grep" | "find" => catalog.direct.push(tool),
                _ if plugins.is_some_and(|plugins| {
                    plugins
                        .tools()
                        .any(|plugin_tool| plugin_tool.name == tool.name)
                }) =>
                {
                    catalog.direct.push(tool)
                }
                _ => catalog.add_optional(tool),
            }
        }
        catalog.direct.extend(
            mcp.direct_definitions()
                .into_iter()
                .filter(|tool| allowed_tools.is_none_or(|allowed| allowed.contains(&tool.name))),
        );
        let searchable_mcp = mcp
            .searchable_definitions()
            .into_iter()
            .filter(|tool| allowed_tools.is_none_or(|allowed| allowed.contains(&tool.name)))
            .collect::<Vec<_>>();
        let mcp_search_enabled = !searchable_mcp.is_empty()
            && (mcp.has_deferred_tools()
                || allowed_tools.is_some_and(|allowed| allowed.contains("tool_search")));
        if mcp_search_enabled || !compact {
            catalog.deferred.extend(searchable_mcp);
        }
        if !scripts_only
            && (compact || mcp_search_enabled || catalog.pending_search)
            && let Some(search) = search
        {
            catalog.direct.push(search);
            if let Some(bridge) = bridge {
                catalog.direct.push(bridge);
            }
        }
        if tools::search_disabled_by_env() {
            catalog.disable_web_search();
        }
        Ok(catalog)
    }

    pub(crate) fn disable_web_search(&mut self) {
        self.remove("web_search");
    }

    /// Keep the advertised sources and direct tools at their prompt snapshot.
    /// A background connection can only contribute searchable definitions.
    pub(super) fn collect_search_tools(&mut self, mcp: &McpClientManager) {
        if self.search_snapshot_len == mcp.definitions().len()
            || self.pending_namespaces.is_empty()
            || !self.direct.iter().any(|tool| tool.name == "tool_search")
            || !mcp.has_deferred_tools()
        {
            return;
        }
        self.search_snapshot_len = mcp.definitions().len();
        let known = self
            .deferred
            .iter()
            .map(|tool| tool.name.clone())
            .collect::<HashSet<_>>();
        self.deferred.extend(
            mcp.searchable_definitions()
                .into_iter()
                .filter(|tool| !known.contains(&tool.name)),
        );
    }

    /// Plan mode and permission rules can change during a run. Keep denied actions
    /// out of both the discovery hints and results without losing them on exit.
    pub(crate) fn for_turn(
        &self,
        root: &Path,
        permissions: &SessionPermissions,
        team_available: bool,
    ) -> Cow<'_, Self> {
        // These actions have a fixed permission boundary. Keep calls that can
        // request approval. Dispatch still authorizes the actual arguments.
        let available = |name: &str, input| {
            let call = ToolCall {
                id: String::new(),
                name: name.to_owned(),
                input,
                arguments_error: None,
            };
            tools::authorize_without_wait(&call, root, permissions, &HashSet::new()).is_ok()
        };
        let mut catalog = Cow::Borrowed(self);
        for tool in self.direct.iter().chain(&self.deferred) {
            let name = tool.name.as_str();
            if !COORDINATION_TOOLS.contains(&name)
                && !matches!(
                    name,
                    "tool_search" | "tool_call" | "send_message" | "request_permissions"
                )
            {
                continue;
            }
            if (!team_available && name.starts_with("team_")) || !available(name, Value::Null) {
                catalog.to_mut().remove(name);
            } else if name == "send_message"
                && (!team_available || !available(name, serde_json::json!({"session":true})))
            {
                let filtered = catalog.to_mut();
                for spec in filtered.direct.iter_mut().chain(&mut filtered.deferred) {
                    if spec.name == name {
                        *spec = tools::send_message_spec(false);
                    }
                }
            }
        }
        catalog
    }

    pub(crate) fn apply_sandbox_tools(
        &mut self,
        permissions: &SessionPermissions,
        review: AccessReview,
    ) {
        permissions.apply_sandbox_tools(&mut self.direct, review);
        // CodeMode can inline the shell declaration even when bash is also a direct tool.
        permissions.apply_sandbox_tools(&mut self.codemode_tools, review);
        self.direct
            .retain(|tool| tool.name != "request_permissions");
        if permissions.resources.enabled
            && let Some(bash) = self.direct.iter().find(|tool| tool.name == "bash")
            && let Some(scope) = bash.input_schema["properties"].get("additionalPermissions")
        {
            let mut scope = scope.clone();
            scope["description"] = Value::from(
                "One or more directories or proxy destinations. Each gets a separate owner decision.",
            );
            self.direct.push(ToolSpec {
                name: "request_permissions".into(),
                description: "Request resources for subsequent default sandboxed bash calls without running a command. The owner may grant each resource for this user turn or this session, or deny it. Check the returned scope before use.".into(),
                input_schema: serde_json::json!({"type":"object","properties":{
                    "justification":{"type":"string","minLength":1},"additionalPermissions":scope
                },"required":["justification","additionalPermissions"],"additionalProperties":false}),
                constrained_sampling: None,
                execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
            });
        }
    }

    pub(crate) fn remove(&mut self, name: &str) {
        self.direct.retain(|tool| tool.name != name);
        self.deferred.retain(|tool| tool.name != name);
        self.codemode_tools.retain(|tool| tool.name != name);
    }

    /// Restrict the top-level Super Agent catalog to coordination tools so
    /// workspace reads, edits, and shell commands execute inside isolated
    /// worker subagents rather than polluting the shared room context.
    pub(crate) fn retain_super_agent_tools(&mut self, allowed: &HashSet<String>) {
        self.direct.retain(|tool| allowed.contains(&tool.name));
        for tool in std::mem::take(&mut self.deferred) {
            if allowed.contains(&tool.name)
                && !self
                    .direct
                    .iter()
                    .any(|existing| existing.name == tool.name)
            {
                self.direct.push(tool);
            }
        }
        self.codemode_tools.clear();
        self.pending_namespaces.clear();
        self.pending_search = false;
        self.compact = false;
    }

    pub(crate) fn restrict_to_workspace(&mut self, workspace: &ToolWorkspace) {
        if workspace.lsp().is_none() {
            self.remove("lsp");
            self.remove("lsp_diagnostics");
            self.codemode_tools
                .retain(|tool| !matches!(tool.name.as_str(), "lsp" | "lsp_diagnostics"));
        }
    }

    pub(super) fn add_optional(&mut self, tool: crate::runtime::model::ToolSpec) {
        if self.compact {
            self.deferred.push(tool);
        } else {
            self.direct.push(tool);
        }
    }

    /// Promote `goal` into the direct tool list while a session goal is active,
    /// or move it back to deferred once cleared (compact mode only, since full
    /// catalogs expose built-in tools directly without `tool_search`).
    pub(crate) fn promote_goal_if_present(&mut self, present: bool) {
        if present {
            if self.direct.iter().any(|tool| tool.name == "goal") {
                self.deferred.retain(|tool| tool.name != "goal");
                return;
            }
            let Some(index) = self.deferred.iter().position(|tool| tool.name == "goal") else {
                return;
            };
            let goal = self.deferred.remove(index);
            let insert_at = self
                .direct
                .iter()
                .position(|tool| {
                    matches!(
                        tool.name.as_str(),
                        "tool_search" | "tool_call" | "request_permissions"
                    )
                })
                .unwrap_or(self.direct.len());
            self.direct.insert(insert_at, goal);
        } else {
            if !self.compact {
                return;
            }
            if self.deferred.iter().any(|tool| tool.name == "goal") {
                self.direct.retain(|tool| tool.name != "goal");
                return;
            }
            let Some(index) = self.direct.iter().position(|tool| tool.name == "goal") else {
                return;
            };
            let goal = self.direct.remove(index);
            let insert_at = self
                .deferred
                .iter()
                .position(|tool| tool.name == "todo")
                .unwrap_or(self.deferred.len());
            self.deferred.insert(insert_at, goal);
        }
    }

    /// Promote core subagent and workflow orchestration tools into the direct
    /// catalog while Ultracode mode is active so delegation needs no extra
    /// `tool_search` turn, or return them to `deferred` when turned off in
    /// compact mode.
    pub(crate) fn promote_ultracode_if_present(&mut self, active: bool) {
        const ULTRACODE_PROMOTED_TOOLS: &[&str] = &[
            "agent",
            "workflow",
            "task_list",
            "task_get",
            "task_stop",
            "send_message",
            "list_agents",
            "agent_workspaces",
            "todo",
        ];
        if active {
            for &name in ULTRACODE_PROMOTED_TOOLS {
                if self.direct.iter().any(|tool| tool.name == name) {
                    self.deferred.retain(|tool| tool.name != name);
                    continue;
                }
                let Some(index) = self.deferred.iter().position(|tool| tool.name == name) else {
                    continue;
                };
                let tool = self.deferred.remove(index);
                let insert_at = self
                    .direct
                    .iter()
                    .position(|existing| {
                        matches!(
                            existing.name.as_str(),
                            "tool_search" | "tool_call" | "request_permissions"
                        )
                    })
                    .unwrap_or(self.direct.len());
                self.direct.insert(insert_at, tool);
            }
        } else {
            if !self.compact {
                return;
            }
            for &name in ULTRACODE_PROMOTED_TOOLS {
                if self.deferred.iter().any(|tool| tool.name == name) {
                    self.direct.retain(|tool| tool.name != name);
                    continue;
                }
                let Some(index) = self.direct.iter().position(|tool| tool.name == name) else {
                    continue;
                };
                let tool = self.direct.remove(index);
                self.deferred.push(tool);
            }
        }
    }

    pub(crate) fn deferred_codemode_prompt(
        &self,
        mcp: &McpClientManager,
        budget: Option<usize>,
    ) -> String {
        crate::runtime::codemode::deferred_catalog_prompt(
            &self.codemode_tools,
            &self.pending_namespaces,
            mcp,
            budget,
        )
    }

    fn describe_search(&self, search: &mut ToolSpec) {
        use std::fmt::Write as _;

        if self.compact {
            const CATEGORY_ORDER: &[&str] = &[
                "Planning & questions",
                "Code intelligence & scripted batching",
                "Parallel & staged delegation",
                "Team & cross-session",
                "External, memory & UI",
                "Other tools",
            ];
            let mut grouped: Vec<(&str, Vec<(&str, &str)>)> = CATEGORY_ORDER
                .iter()
                .map(|category| (*category, Vec::new()))
                .collect();
            for (name, use_case) in tools::DEFERRED_TOOL_HINTS
                .iter()
                .filter(|(name, _)| self.deferred.iter().any(|tool| tool.name == *name))
            {
                let category = deferred_tool_category(name);
                if let Some((_, entries)) = grouped.iter_mut().find(|(label, _)| *label == category)
                {
                    entries.push((*name, *use_case));
                }
            }
            if grouped.iter().any(|(_, entries)| !entries.is_empty()) {
                search
                    .description
                    .push_str("\n\nAdditional capabilities available in this session:");
                for (category, entries) in grouped {
                    if entries.is_empty() {
                        continue;
                    }
                    let _ = write!(search.description, "\n\n{category}:");
                    for (name, use_case) in entries {
                        let _ = write!(search.description, "\n- {name} — {use_case}.");
                    }
                }
            }
        }
        let mut mcp_sources = self
            .deferred
            .iter()
            .filter_map(|tool| {
                let (server, _) = tool.name.strip_prefix("mcp__")?.split_once("__")?;
                Some(server)
            })
            .collect::<std::collections::BTreeSet<_>>();
        if self.pending_search || !mcp_sources.is_empty() {
            mcp_sources.extend(self.pending_namespaces.iter().map(String::as_str));
        }
        if !mcp_sources.is_empty() {
            search
                .description
                .push_str("\n\nSearch MCP tools by server and action. Sources include ");
            for (index, source) in mcp_sources.iter().take(8).enumerate() {
                if index > 0 {
                    search.description.push_str(", ");
                }
                search.description.push_str(source);
            }
            search.description.push('.');
        }
    }

    pub(crate) fn for_provider(
        &self,
        messages: &[Message],
        mcp: &McpClientManager,
        budget: Option<usize>,
        provider: &crate::runtime::provider::ProviderClient,
    ) -> RequestTools {
        self.project(messages, mcp, budget, provider.supports_responses_search())
    }

    pub(crate) fn visible(
        &self,
        messages: &[Message],
        mcp: &McpClientManager,
        budget: Option<usize>,
    ) -> RequestTools {
        self.project(messages, mcp, budget, false)
    }

    fn project(
        &self,
        messages: &[Message],
        mcp: &McpClientManager,
        codemode_inline_budget: Option<usize>,
        native: bool,
    ) -> RequestTools {
        let mut visible = self.direct.clone();
        let search_enabled = (!self.deferred.is_empty() || self.pending_search)
            && visible.iter().any(|t| t.name == "tool_search");
        let bridge = search_enabled && !native && visible.iter().any(|t| t.name == "tool_call");
        visible.retain(|tool| match tool.name.as_str() {
            "tool_call" => bridge,
            "tool_search" => search_enabled && (native || bridge),
            _ => true,
        });
        if let Some(search) = visible.iter_mut().find(|tool| tool.name == "tool_search") {
            if bridge {
                search.description = "Find deferred tools by exact name, select:name1,name2, or short English keywords. Use tool_call with returned schemas starting on the next request.".to_owned();
            }
            self.describe_search(search);
        }
        let mut codemode_prompt = crate::runtime::codemode::prepare_model_tools(
            &mut visible,
            &self.codemode_tools,
            &self.pending_namespaces,
            mcp,
            self.codemode_mode,
            codemode_inline_budget,
        );
        // Only native providers can put declarations at the original search result.
        // A local discovery must never change this list or the Code Mode prompt.
        if native && search_enabled {
            for name in restored_tool_search_names(messages) {
                if let Some(tool) = self.deferred.iter().find(|tool| tool.name == name)
                    && !visible.iter().any(|active| active.name == name)
                {
                    if tool.name == "codemode" {
                        codemode_prompt =
                            self.deferred_codemode_prompt(mcp, codemode_inline_budget);
                    }
                    visible.push(tool.clone());
                }
            }
        }
        RequestTools {
            specs: visible,
            codemode_prompt,
            codemode_shell_permissions: if self.codemode_mode == CodeModeMode::Only {
                shell_permission_modes(&self.codemode_tools).map(<[Value]>::to_vec)
            } else {
                None
            },
            deferred_coordination: COORDINATION_TOOLS
                .iter()
                .copied()
                .filter(|name| self.deferred.iter().any(|tool| tool.name == *name))
                .collect(),
        }
    }
}

fn deferred_tool_category(name: &str) -> &'static str {
    match name {
        "todo" | "ask" | "goal" | crate::runtime::action_review::TOOL_NAME => {
            "Planning & questions"
        }
        "lsp" | "lsp_diagnostics" | "ls" | "codemode" => "Code intelligence & scripted batching",
        "agent" | "workflow" | "agent_workspaces" | "send_message" | "task_get" | "task_stop"
        | "task_list" | "list_agents" => "Parallel & staged delegation",
        "host_tasks" | "session_search" => "Team & cross-session",
        name if name.starts_with("team_") => "Team & cross-session",
        "web_search"
        | "web_fetch"
        | crate::protocol::browser_use::TOOL_NAME
        | "image_generate"
        | "computer_use"
        | crate::runtime::html_preview::TOOL_NAME => "External, memory & UI",
        _ => "Other tools",
    }
}

fn restored_tool_search_names(messages: &[Message]) -> Vec<&str> {
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    for message in messages {
        let Some(loaded) = message.loaded_tools() else {
            continue;
        };
        for name in loaded
            .iter()
            .filter_map(Value::as_str)
            .map(crate::protocol::browser_use::canonical_tool_name)
        {
            if seen.insert(name) {
                names.push(name);
            }
        }
    }
    names
}

pub(super) fn search_matches<'a>(
    input: &Value,
    active_tools: &'a [ToolSpec],
    deferred: &'a [ToolSpec],
) -> Result<Vec<&'a ToolSpec>> {
    const DEFAULT_LIMIT: usize = 8;

    let query = input
        .get("query")
        .and_then(Value::as_str)
        .context("`query` must be a string")?
        .trim();
    if query.is_empty() {
        anyhow::bail!("`query` must not be empty");
    }
    let limit = match input.get("limit") {
        None => DEFAULT_LIMIT,
        Some(value) => value
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
            .filter(|value| *value > 0)
            .context("`limit` must be a positive integer")?,
    };
    let active_names = active_tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<HashSet<_>>();
    let candidates = active_tools
        .iter()
        // The search description contains other tools' names and use cases.
        .filter(|tool| {
            !matches!(tool.name.as_str(), "tool_search" | "tool_call") || tool.name == query
        })
        .chain(
            deferred
                .iter()
                .filter(|tool| !active_names.contains(tool.name.as_str())),
        )
        .collect::<Vec<_>>();
    if let Some(list) = query.strip_prefix("select:") {
        let mut seen = HashSet::new();
        return Ok(list
            .split(',')
            .map(str::trim)
            .map(crate::protocol::browser_use::canonical_tool_name)
            .filter(|name| seen.insert(*name))
            .filter_map(|name| candidates.iter().copied().find(|tool| tool.name == name))
            .take(limit)
            .collect());
    }
    let exact = crate::protocol::browser_use::canonical_tool_name(query);
    let matches = if let Some(index) = candidates.iter().position(|tool| tool.name == exact) {
        vec![index]
    } else {
        crate::runtime::codemode::search_tool_specs(query, limit, &candidates)
    };
    Ok(matches.into_iter().map(|index| candidates[index]).collect())
}

pub(super) fn search_and_load_tools(
    input: &Value,
    active_tools: &mut Vec<crate::runtime::model::ToolSpec>,
    request_tool_names: &HashSet<String>,
    deferred: &[crate::runtime::model::ToolSpec],
) -> Result<(String, Vec<String>)> {
    use std::fmt::Write as _;

    let matches = search_matches(input, active_tools, deferred)?;
    if matches.is_empty() {
        return Ok((
            "No matching tools in this session's tool catalog.".to_owned(),
            Vec::new(),
        ));
    }

    let mut text = String::from("Matching tools:");
    let mut loaded = Vec::new();
    for tool in matches {
        let availability = if request_tool_names.contains(&tool.name) {
            "already available"
        } else {
            "available on the next model request"
        };
        let description = tool.description.trim().lines().next().unwrap_or_default();
        let _ = write!(text, "\n- {} ({availability}): {description}", tool.name);
        if !active_tools.iter().any(|active| active.name == tool.name) {
            loaded.push(tool.clone());
        }
    }
    let names = loaded
        .iter()
        .map(|tool| tool.name.clone())
        .collect::<Vec<_>>();
    active_tools.extend(loaded);
    Ok((text, names))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::agent::tool_result_message_with_details;

    #[test]
    fn model_prompt_requests_approval_before_the_first_shell_attempt() -> Result<()> {
        use crate::runtime::permissions::{ApprovalPolicy, PermissionPreset, PermissionRules};

        let mcp = McpClientManager::empty(std::env::current_dir()?);
        let provider = crate::runtime::provider::ProviderClient::new_with_model_record(
            "openai".parse()?,
            Some("openai-responses".parse()?),
            ("gpt-6.3-astra", None),
            "test-key".into(),
            None,
            None,
            None,
        )?;
        for mode in [CodeModeMode::On, CodeModeMode::Only] {
            let mut catalog = ModelToolCatalog::new(
                &mcp,
                None,
                None,
                mode,
                false,
                false,
                EditToolPreference::Replacements,
            )?;
            for (policy, has_reviewer, can_ask) in [
                (ApprovalPolicy::OnRequest, true, true),
                (ApprovalPolicy::OnRequest, false, false),
                (ApprovalPolicy::Never, true, false),
            ] {
                let mut axes = PermissionPreset::AskForApproval.axes();
                axes.approval = policy;
                let permissions =
                    SessionPermissions::from_axes(axes, PermissionRules::empty(), true);
                catalog.apply_sandbox_tools(&permissions, AccessReview::new(None, has_reviewer));
                let mut visible = catalog.visible(&[], &mcp, None);
                let prompt =
                    crate::runtime::agent::model_system_prompt("", &mut visible, &provider);
                assert_eq!(
                    prompt.contains("request approval before the first attempt"),
                    can_ask,
                    "{mode:?} with {policy:?}: {prompt}"
                );
                if can_ask {
                    assert!(prompt.contains("`require_escalated`"), "{prompt}");
                    assert!(
                        !prompt.contains("`with_additional_permissions`"),
                        "{prompt}"
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn compact_tools_keep_shell_and_plan_declarations_stable() -> Result<()> {
        let mcp = McpClientManager::empty(std::env::current_dir()?);
        let catalog = ModelToolCatalog::new(
            &mcp,
            None,
            None,
            CodeModeMode::On,
            false,
            true,
            EditToolPreference::Replacements,
        )?;
        let result = |tool: &str, status: &str| {
            tool_result_message_with_details(
                &ToolCall {
                    id: tool.to_owned(),
                    name: tool.to_owned(),
                    input: Value::Null,
                    arguments_error: None,
                },
                String::new(),
                false,
                None,
                serde_json::json!({"sessionId": "cmd-1", "status": status}),
            )
        };
        let initial = catalog.visible(&[], &mcp, None);
        let mut messages = vec![result("bash", "running")];
        let active = catalog.visible(&messages, &mcp, None);
        assert!(
            active.specs.iter().any(|tool| tool.name == "write_stdin"),
            "write_stdin must stay direct in compact mode"
        );
        assert!(
            !active
                .specs
                .iter()
                .any(|tool| tool.name == "exit_plan_mode"),
            "exit_plan_mode must be removed from the catalog"
        );
        assert!(
            active.specs.iter().any(|tool| tool.name == "ps"),
            "ps must stay direct in compact mode"
        );
        assert!(
            !active.specs.iter().any(|tool| tool.name == "goal"),
            "goal starts deferred when no goal is active"
        );
        assert!(catalog.deferred.iter().any(|tool| tool.name == "goal"));
        messages.push(result("write_stdin", "exited"));
        let finished = catalog.visible(&messages, &mcp, None);
        let names = |view: &RequestTools| {
            view.specs
                .iter()
                .map(|tool| tool.name.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&initial), names(&active));
        assert_eq!(names(&active), names(&finished));
        Ok(())
    }

    #[test]
    fn promote_goal_if_present_toggles_direct_and_deferred() -> Result<()> {
        let mcp = McpClientManager::empty(std::env::current_dir()?);
        let mut catalog = ModelToolCatalog::new(
            &mcp,
            None,
            None,
            CodeModeMode::On,
            false,
            true,
            EditToolPreference::Replacements,
        )?;
        let count_goal = |specs: &[ToolSpec]| specs.iter().filter(|t| t.name == "goal").count();
        let search_desc = |cat: &ModelToolCatalog| {
            cat.visible(&[], &mcp, None)
                .specs
                .into_iter()
                .find(|t| t.name == "tool_search")
                .map(|t| t.description)
                .unwrap_or_default()
        };

        // Initially deferred in compact mode when no goal is active.
        assert_eq!(count_goal(&catalog.direct), 0);
        assert_eq!(count_goal(&catalog.deferred), 1);
        assert!(search_desc(&catalog).contains("\n- goal — "));

        // Calling with false keeps it deferred without duplicating.
        catalog.promote_goal_if_present(false);
        assert_eq!(count_goal(&catalog.direct), 0);
        assert_eq!(count_goal(&catalog.deferred), 1);

        // Promoting moves goal directly before tool_search/tool_call.
        catalog.promote_goal_if_present(true);
        assert_eq!(count_goal(&catalog.direct), 1);
        assert_eq!(count_goal(&catalog.deferred), 0);
        assert!(!search_desc(&catalog).contains("\n- goal — "));
        let goal_pos = catalog
            .direct
            .iter()
            .position(|t| t.name == "goal")
            .unwrap();
        let search_pos = catalog
            .direct
            .iter()
            .position(|t| t.name == "tool_search")
            .unwrap();
        assert!(goal_pos < search_pos);

        // Repeated promotion is idempotent.
        catalog.promote_goal_if_present(true);
        assert_eq!(count_goal(&catalog.direct), 1);
        assert_eq!(count_goal(&catalog.deferred), 0);

        // Toggling back returns goal to deferred deterministically.
        catalog.promote_goal_if_present(false);
        assert_eq!(count_goal(&catalog.direct), 0);
        assert_eq!(count_goal(&catalog.deferred), 1);
        assert!(search_desc(&catalog).contains("\n- goal — "));

        // Full catalogs keep goal direct even when no goal is active.
        let mut full = ModelToolCatalog::new(
            &mcp,
            None,
            None,
            CodeModeMode::On,
            false,
            false,
            EditToolPreference::Replacements,
        )?;
        assert_eq!(count_goal(&full.direct), 1);
        full.promote_goal_if_present(false);
        assert_eq!(count_goal(&full.direct), 1);
        assert_eq!(count_goal(&full.deferred), 0);
        Ok(())
    }

    #[test]
    fn promote_ultracode_if_present_toggles_direct_and_deferred() -> Result<()> {
        let mcp = McpClientManager::empty(std::env::current_dir()?);
        let mut catalog = ModelToolCatalog::new(
            &mcp,
            None,
            None,
            CodeModeMode::On,
            false,
            true,
            EditToolPreference::Replacements,
        )?;
        let expected = [
            "agent",
            "workflow",
            "task_list",
            "task_get",
            "task_stop",
            "send_message",
            "list_agents",
            "agent_workspaces",
            "todo",
        ];
        for name in expected {
            assert!(!catalog.direct.iter().any(|t| t.name == name), "{name}");
            assert!(catalog.deferred.iter().any(|t| t.name == name), "{name}");
        }

        catalog.promote_ultracode_if_present(true);
        let search_pos = catalog
            .direct
            .iter()
            .position(|t| t.name == "tool_search")
            .unwrap();
        let search_desc = catalog
            .visible(&[], &mcp, None)
            .specs
            .into_iter()
            .find(|t| t.name == "tool_search")
            .map(|t| t.description)
            .unwrap_or_default();
        for name in expected {
            let pos = catalog
                .direct
                .iter()
                .position(|t| t.name == name)
                .unwrap_or_else(|| panic!("{name} must be promoted to direct"));
            assert!(pos < search_pos, "{name} must appear before tool_search");
            assert!(!catalog.deferred.iter().any(|t| t.name == name), "{name}");
            assert!(!search_desc.contains(&format!("\n- {name} — ")), "{name}");
        }

        // Idempotent when called repeatedly.
        catalog.promote_ultracode_if_present(true);
        assert_eq!(
            catalog.direct.iter().filter(|t| t.name == "agent").count(),
            1
        );

        // Turning off returns promoted tools to deferred in compact mode.
        catalog.promote_ultracode_if_present(false);
        for name in expected {
            assert!(!catalog.direct.iter().any(|t| t.name == name), "{name}");
            assert!(catalog.deferred.iter().any(|t| t.name == name), "{name}");
        }
        Ok(())
    }

    #[test]
    fn the_patch_tool_follows_the_models_editing_preference() -> Result<()> {
        let mcp = McpClientManager::empty(std::env::current_dir()?);
        let visible = |model: &str, compact: bool| -> Result<Vec<String>> {
            let catalog = ModelToolCatalog::new(
                &mcp,
                None,
                None,
                CodeModeMode::On,
                false,
                compact,
                EditToolPreference::for_model(model, None),
            )?;
            Ok(catalog
                .visible(&[], &mcp, None)
                .specs
                .into_iter()
                .map(|tool| tool.name)
                .collect())
        };
        for model in [
            "gpt-5",
            "gpt-5.3-codex",
            "gpt-6.3-astra",
            "openai/gpt-5.4",
            "codex-mini-latest",
        ] {
            for compact in [false, true] {
                let names = visible(model, compact)?;
                assert!(
                    names.iter().any(|name| name == "apply_patch"),
                    "{model} (compact: {compact}) must be offered the patch tool"
                );
                // The exact-text tools stay, so an existing workflow or path
                // rule that names `edit` or `write` keeps working.
                assert!(
                    names.iter().any(|name| name == "edit")
                        && names.iter().any(|name| name == "write"),
                    "{model} keeps edit and write"
                );
            }
        }
        // Catalog metadata decides for renamed and custom models, in both
        // directions, without touching the id heuristic.
        {
            let catalog = ModelToolCatalog::new(
                &mcp,
                None,
                None,
                CodeModeMode::On,
                false,
                false,
                EditToolPreference::for_model(
                    "renamed-model",
                    Some(&serde_json::json!({"applyPatch": true})),
                ),
            )?;
            let names: Vec<String> = catalog
                .visible(&[], &mcp, None)
                .specs
                .into_iter()
                .map(|tool| tool.name)
                .collect();
            assert!(names.iter().any(|name| name == "apply_patch"));
        }
        {
            let catalog = ModelToolCatalog::new(
                &mcp,
                None,
                None,
                CodeModeMode::On,
                false,
                false,
                EditToolPreference::for_model(
                    "gpt-5",
                    Some(&serde_json::json!({"applyPatch": false})),
                ),
            )?;
            let names: Vec<String> = catalog
                .visible(&[], &mcp, None)
                .specs
                .into_iter()
                .map(|tool| tool.name)
                .collect();
            assert!(!names.iter().any(|name| name == "apply_patch"));
        }
        for model in [
            "claude-sonnet-4.5",
            "gpt-4o",
            "gemini-2.5-pro",
            "gpt-50-preview",
            "mistral-large",
        ] {
            let names = visible(model, false)?;
            assert!(
                !names.iter().any(|name| name == "apply_patch"),
                "{model} must not be offered the patch tool"
            );
        }
        Ok(())
    }

    /// An explicit tool list is the user's decision, so it overrides the
    /// model's default editing tools in both directions.
    #[test]
    fn an_explicit_tool_list_selects_the_patch_tool_on_any_model() -> Result<()> {
        let mcp = McpClientManager::empty(std::env::current_dir()?);
        let allowed = HashSet::from([tools::APPLY_PATCH_TOOL_NAME.to_owned()]);
        let catalog = ModelToolCatalog::new(
            &mcp,
            None,
            Some(&allowed),
            CodeModeMode::On,
            false,
            false,
            EditToolPreference::Replacements,
        )?;
        let names = catalog
            .visible(&[], &mcp, None)
            .specs
            .into_iter()
            .map(|tool| tool.name)
            .collect::<Vec<_>>();
        assert_eq!(names, [tools::APPLY_PATCH_TOOL_NAME]);
        Ok(())
    }

    #[test]
    fn compact_catalog_finds_collaboration_tools_by_capability() -> Result<()> {
        let mcp = McpClientManager::empty(std::env::current_dir()?);
        let catalog = ModelToolCatalog::new(
            &mcp,
            None,
            None,
            CodeModeMode::On,
            false,
            true,
            EditToolPreference::Replacements,
        )?;
        for (query, expected) in [
            ("delegate work", "agent"),
            ("parallel investigations", "agent"),
            ("parallel assignments in one session", "agent"),
            ("dependent implementation stages", "workflow"),
            ("join a team", "team_session_list"),
            ("spawn teammates", "team_session_create"),
            ("create a team", "team_task_create"),
            ("handoffs between independent sessions", "team_task_create"),
            ("coordinate multiple repositories", "team_task_create"),
            ("shared ownership", "team_task_create"),
        ] {
            let mut active = catalog.visible(&[], &mcp, None).specs;
            let names: HashSet<_> = active.iter().map(|tool| tool.name.clone()).collect();
            assert!(!names.contains(expected));
            let (_, loaded) = search_and_load_tools(
                &serde_json::json!({"query": query, "limit": 1}),
                &mut active,
                &names,
                &catalog.deferred,
            )?;
            assert_eq!(loaded, [expected], "{query}");
        }

        // Request-time guidance on the agent tool also competes for search results.
        let provider = crate::runtime::provider::ProviderClient::new_with_model_record(
            "openai".parse()?,
            Some("openai-responses".parse()?),
            ("gpt-6.3-astra", None),
            "test-key".into(),
            None,
            None,
            None,
        )?;
        let loaded = tool_result_message_with_details(
            &ToolCall {
                id: "find".into(),
                name: "tool_search".into(),
                input: Value::Null,
                arguments_error: None,
            },
            String::new(),
            false,
            None,
            serde_json::json!({"loaded":["team_task_create", "team_session_list", "team_task_update", "agent", "todo"]}),
        );
        let mut active = catalog.project(&[loaded], &mcp, None, true);
        crate::runtime::agent::model_system_prompt("", &mut active, &provider);
        let names = active.specs.iter().map(|tool| tool.name.clone()).collect();
        let (matches, loaded) = search_and_load_tools(
            &serde_json::json!({"query":"team_task_update assign owner claim unassigned task","limit":3}),
            &mut active.specs,
            &names,
            &catalog.deferred,
        )?;
        assert!(
            loaded.iter().any(|name| name == "team_task_claim"),
            "{matches}"
        );
        Ok(())
    }
}
