//! Request-visible tool definitions and deferred tool discovery.

use std::collections::HashSet;

use anyhow::{Context, Result};
use serde_json::Value;

use crate::runtime::{
    CodeModeMode, ToolWorkspace,
    mcp::McpClientManager,
    model::{Message, ToolSpec},
    plugins::PluginManager,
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
    )?;
    Ok(
        catalog.visible(messages, mcp, codemode_inline_budget, false, false, |_| {
            false
        }),
    )
}

/// Exposure changes the request only. Dispatch still enforces the advertised set and permissions.
pub(crate) struct ModelToolCatalog {
    pub(super) direct: Vec<crate::runtime::model::ToolSpec>,
    pub(super) deferred: Vec<crate::runtime::model::ToolSpec>,
    write_stdin: Option<crate::runtime::model::ToolSpec>,
    exit_plan_mode: Option<crate::runtime::model::ToolSpec>,
    compact: bool,
    codemode_mode: CodeModeMode,
    codemode_tools: Vec<ToolSpec>,
}

// Short use cases tell the model when a deferred schema is worth loading.
const DEFERRED_TOOL_HINTS: &[(&str, &str)] = &[
    (
        crate::runtime::action_review::TOOL_NAME,
        "independently assess a proposed action or inspect recent reviews",
    ),
    ("lsp", "resolve symbol definitions, references, or types"),
    (
        "lsp_diagnostics",
        "get language-server diagnostics for specific files",
    ),
    ("todo", "track progress on a multi-step task"),
    (
        "goal",
        "track a substantial, verifiable outcome across turns",
    ),
    (
        "ask",
        "request a user decision or clarification before ending the turn, even when independent work can continue",
    ),
    (
        "agent",
        "delegate independent work together in one tasks batch when permitted",
    ),
    ("list_agents", "find a suitable subagent role"),
    (
        "workflow",
        "coordinate multi-stage exploration, implementation, and verification across subagents",
    ),
    ("team_session_list", "find teammates for coordination"),
    (
        "codemode",
        "combine tool calls or aggregate results inside JavaScript",
    ),
    (
        "session_search",
        "recover prior conversation context in this workspace",
    ),
    ("web_search", "find current public information"),
    ("web_fetch", "read a known URL"),
    ("create_preview", "publish an interactive HTML preview"),
    (
        crate::protocol::browser_use::TOOL_NAME,
        "test or inspect a live web UI",
    ),
    ("computer_use", "operate an authorized desktop"),
    ("host_tasks", "coordinate with the connected Host"),
];

impl ModelToolCatalog {
    pub(crate) fn new(
        mcp: &McpClientManager,
        plugins: Option<&PluginManager>,
        allowed_tools: Option<&HashSet<String>>,
        codemode_mode: CodeModeMode,
        session_search_enabled: bool,
        compact: bool,
    ) -> Result<Self> {
        let definitions =
            tools::definitions_for_with_plugins(allowed_tools, plugins, session_search_enabled)?;
        let scripts_only = codemode_mode == CodeModeMode::Only
            && definitions.iter().any(|tool| tool.name == "codemode");
        let compact = compact && allowed_tools.is_none() && !scripts_only;
        let codemode_tools = if scripts_only {
            let mut listed = tools::definitions_for(allowed_tools)?;
            listed.extend(
                mcp.definitions()
                    .iter()
                    .filter(|tool| allowed_tools.is_none_or(|allowed| allowed.contains(&tool.name)))
                    .cloned(),
            );
            listed.retain(|tool| tools::is_codemode_tool(&tool.name));
            listed
        } else {
            mcp.codemode_definitions()
                .into_iter()
                .filter(|tool| allowed_tools.is_none_or(|allowed| allowed.contains(&tool.name)))
                .collect()
        };
        let mut catalog = Self {
            direct: Vec::new(),
            deferred: Vec::new(),
            write_stdin: None,
            exit_plan_mode: None,
            compact,
            codemode_mode,
            codemode_tools,
        };
        let mut search = None;
        for tool in definitions {
            match tool.name.as_str() {
                "tool_search" => search = Some(tool),
                crate::runtime::html_preview::TOOL_NAME => {}
                "write_stdin" if compact => catalog.write_stdin = Some(tool),
                "exit_plan_mode" if compact => catalog.exit_plan_mode = Some(tool),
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
            && (compact || mcp_search_enabled)
            && let Some(search) = search
        {
            catalog.direct.push(search);
        }
        if tools::search_disabled_by_env() {
            catalog.disable_web_search();
        }
        Ok(catalog)
    }

    pub(crate) fn disable_web_search(&mut self) {
        self.remove("web_search");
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
        self.write_stdin = None;
        self.exit_plan_mode = None;
        self.codemode_tools.clear();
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

    fn describe_search(&self, search: &mut ToolSpec) {
        use std::fmt::Write as _;

        let hints = DEFERRED_TOOL_HINTS
            .iter()
            .filter(|(name, _)| self.deferred.iter().any(|tool| tool.name == *name));
        if self.compact {
            search.description.push_str(
                "\n\nSearch by exact tool name for these capabilities when relevant to the task:",
            );
            for (name, use_case) in hints {
                let _ = write!(search.description, "\n- {name} — {use_case}.");
            }
        }
        let mcp_sources = self
            .deferred
            .iter()
            .filter_map(|tool| {
                let (server, _) = tool.name.strip_prefix("mcp__")?.split_once("__")?;
                Some(server)
            })
            .collect::<std::collections::BTreeSet<_>>();
        if !mcp_sources.is_empty() {
            search.description.push_str("\n\nFor connected MCP tools, search by server name and the action needed. MCP sources include ");
            for (index, source) in mcp_sources.iter().take(8).enumerate() {
                if index > 0 {
                    search.description.push_str(", ");
                }
                search.description.push_str(source);
            }
            search.description.push('.');
        }
    }

    pub(crate) fn visible(
        &self,
        messages: &[Message],
        mcp: &McpClientManager,
        codemode_inline_budget: Option<usize>,
        plan_active: bool,
        goal_active: bool,
        shell_session_available: impl Fn(&str) -> bool,
    ) -> Vec<crate::runtime::model::ToolSpec> {
        let mut visible = self.direct.clone();
        if let Some(search) = visible.iter_mut().find(|tool| tool.name == "tool_search") {
            self.describe_search(search);
        }
        for name in restored_tool_search_names(messages) {
            if let Some(tool) = self.deferred.iter().find(|tool| tool.name == name)
                && !visible.iter().any(|active| active.name == name)
            {
                visible.push(tool.clone());
            }
        }
        if goal_active
            && !visible.iter().any(|tool| tool.name == "goal")
            && let Some(tool) = self.deferred.iter().find(|tool| tool.name == "goal")
        {
            visible.push(tool.clone());
        }
        if let Some(tool) = &self.write_stdin
            && has_pending_shell_output(messages, shell_session_available)
        {
            visible.push(tool.clone());
        }
        if let Some(tool) = &self.exit_plan_mode
            && plan_active
        {
            visible.push(tool.clone());
        }
        if visible.iter().any(|tool| tool.name == "codemode") {
            crate::runtime::codemode::apply_model_tool_descriptions(
                &mut visible,
                &self.codemode_tools,
                mcp,
                self.codemode_mode,
                codemode_inline_budget,
            );
        }
        visible
    }
}

fn has_pending_shell_output(
    messages: &[Message],
    shell_session_available: impl Fn(&str) -> bool,
) -> bool {
    let mut seen = HashSet::new();
    for message in messages.iter().rev() {
        let Message::ToolResult {
            replay: Some(result),
            ..
        } = message
        else {
            continue;
        };
        if !matches!(result.tool_name.as_str(), "bash" | "write_stdin") {
            continue;
        }
        let Some(details) = &result.details else {
            continue;
        };
        if let Some(id) = details["sessionId"].as_str()
            && seen.insert(id)
            && details["status"] == "running"
            && shell_session_available(id)
        {
            return true;
        }
    }
    false
}

fn restored_tool_search_names(messages: &[Message]) -> Vec<&str> {
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    for message in messages {
        let Message::ToolResult {
            is_error: false,
            replay: Some(replay),
            ..
        } = message
        else {
            continue;
        };
        if replay.tool_name != "tool_search" || replay.is_error {
            continue;
        }
        let Some(loaded) = replay
            .details
            .as_ref()
            .and_then(|details| details.get("loaded"))
            .and_then(Value::as_array)
        else {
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

pub(super) fn search_and_load_tools(
    input: &Value,
    active_tools: &mut Vec<crate::runtime::model::ToolSpec>,
    request_tool_names: &HashSet<String>,
    deferred: &[crate::runtime::model::ToolSpec],
) -> Result<(String, Vec<String>)> {
    use std::fmt::Write as _;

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
        .filter(|tool| tool.name != "tool_search" || tool.name == query)
        .chain(
            deferred
                .iter()
                .filter(|tool| !active_names.contains(tool.name.as_str())),
        )
        .collect::<Vec<_>>();
    let exact = crate::protocol::browser_use::canonical_tool_name(query);
    let matches = if let Some(index) = candidates.iter().position(|tool| tool.name == exact) {
        vec![index]
    } else {
        crate::runtime::codemode::search_tool_specs(query, limit, &candidates)
    };
    if matches.is_empty() {
        return Ok((
            "No matching tools in this session's tool catalog.".to_owned(),
            Vec::new(),
        ));
    }

    let mut text = String::from("Matching tools:");
    let mut loaded = Vec::new();
    for index in matches {
        let tool = candidates[index];
        let availability = if request_tool_names.contains(&tool.name) {
            "already available"
        } else {
            "available on the next model request"
        };
        let description = tool.description.trim().lines().next().unwrap_or_default();
        let _ = write!(text, "\n- {} ({availability}): {description}", tool.name);
        if !active_names.contains(tool.name.as_str()) {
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
    use crate::runtime::model::ToolCall;

    #[test]
    fn disabled_web_search_is_absent_from_direct_deferred_and_script_catalogs() -> Result<()> {
        let mcp = McpClientManager::empty(std::env::current_dir()?);
        for (mode, compact) in [
            (CodeModeMode::On, false),
            (CodeModeMode::On, true),
            (CodeModeMode::Only, true),
        ] {
            let mut catalog = ModelToolCatalog::new(&mcp, None, None, mode, false, compact)?;
            catalog.disable_web_search();
            assert!(
                !catalog
                    .direct
                    .iter()
                    .chain(&catalog.deferred)
                    .chain(&catalog.codemode_tools)
                    .any(|tool| tool.name == "web_search")
            );
            assert!(
                catalog
                    .visible(&[], &mcp, None, false, false, |_| false)
                    .iter()
                    .all(|tool| tool.name != "web_search"
                        && !tool.description.contains("web_search"))
            );
        }
        Ok(())
    }

    #[test]
    fn compact_discovery_omits_unavailable_language_servers() -> Result<()> {
        let root = tempfile::tempdir()?;
        let workspace = ToolWorkspace::local_with_trust(root.path(), false)?;
        let mcp = McpClientManager::empty(root.path().to_owned());
        let mut catalog = ModelToolCatalog::new(&mcp, None, None, CodeModeMode::On, false, true)?;
        catalog.restrict_to_workspace(&workspace);
        let tools = catalog.visible(&[], &mcp, None, false, false, |_| false);
        let search = tools
            .iter()
            .find(|tool| tool.name == "tool_search")
            .unwrap();
        assert!(!search.description.contains("lsp"));
        assert!(
            !catalog
                .deferred
                .iter()
                .any(|tool| tool.name.starts_with("lsp"))
        );

        let allowed = HashSet::from([
            "read".to_owned(),
            "lsp".to_owned(),
            "lsp_diagnostics".to_owned(),
        ]);
        let mut subagent_catalog =
            ModelToolCatalog::new(&mcp, None, Some(&allowed), CodeModeMode::On, false, true)?;
        subagent_catalog.restrict_to_workspace(&workspace);
        assert!(
            !subagent_catalog
                .visible(&[], &mcp, None, false, false, |_| false)
                .iter()
                .any(|tool| tool.name.starts_with("lsp"))
        );

        let trusted = ToolWorkspace::local(root.path())?;
        let mut trusted_catalog =
            ModelToolCatalog::new(&mcp, None, Some(&allowed), CodeModeMode::On, false, true)?;
        trusted_catalog.restrict_to_workspace(&trusted);
        assert!(
            trusted_catalog
                .visible(&[], &mcp, None, false, false, |_| false)
                .iter()
                .any(|tool| tool.name == "lsp")
        );
        Ok(())
    }

    #[test]
    fn compact_tools_follow_plan_goal_and_shell_session_state() -> Result<()> {
        let mcp = McpClientManager::empty(std::env::current_dir()?);
        let catalog = ModelToolCatalog::new(&mcp, None, None, CodeModeMode::On, false, true)?;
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
        let mut messages = vec![result("bash", "running")];
        let active = catalog.visible(&messages, &mcp, None, true, true, |id| id == "cmd-1");
        assert_eq!(active.len(), 10);
        for name in ["write_stdin", "exit_plan_mode", "goal"] {
            assert!(active.iter().any(|tool| tool.name == name), "{name}");
        }
        assert_eq!(
            catalog
                .visible(&messages, &mcp, None, false, false, |_| false)
                .len(),
            7
        );
        messages.push(result("write_stdin", "exited"));
        assert_eq!(
            catalog
                .visible(&messages, &mcp, None, false, false, |_| true)
                .len(),
            7
        );
        Ok(())
    }

    #[test]
    fn legacy_browser_searches_restore_only_the_canonical_tool() -> Result<()> {
        let mcp = McpClientManager::empty(std::env::current_dir()?);
        let mut catalog = ModelToolCatalog::new(&mcp, None, None, CodeModeMode::On, false, true)?;
        catalog.add_optional(crate::runtime::browser_use::definition());
        let result = tool_result_message_with_details(
            &ToolCall {
                id: "saved".to_owned(),
                name: "tool_search".to_owned(),
                input: serde_json::json!({"query":"browser"}),
                arguments_error: None,
            },
            "old browser tool selection".to_owned(),
            false,
            None,
            serde_json::json!({"loaded":["browser", "browser_use"]}),
        );
        let restored = catalog.visible(&[result], &mcp, None, false, false, |_| false);
        assert_eq!(
            restored
                .iter()
                .filter(|tool| tool.name == "browser_use")
                .count(),
            1
        );
        assert!(restored.iter().all(|tool| tool.name != "browser"));
        let mut active = catalog.visible(&[], &mcp, None, false, false, |_| false);
        let names = active.iter().map(|tool| tool.name.clone()).collect();
        let (_, loaded) = search_and_load_tools(
            &serde_json::json!({"query":"browser"}),
            &mut active,
            &names,
            &catalog.deferred,
        )?;
        assert_eq!(loaded, ["browser_use"]);
        Ok(())
    }

    #[test]
    fn tool_search_reports_workflow_before_and_after_activation() -> Result<()> {
        let mcp = McpClientManager::empty(std::env::current_dir()?);
        let catalog = ModelToolCatalog::new(&mcp, None, None, CodeModeMode::On, false, true)?;
        let mut active = catalog.visible(&[], &mcp, None, false, false, |_| false);
        let mut request_names = active.iter().map(|tool| tool.name.clone()).collect();
        let query = serde_json::json!({"query": "workflow"});

        let (result, loaded) =
            search_and_load_tools(&query, &mut active, &request_names, &catalog.deferred)?;
        assert_eq!(loaded, ["workflow"]);
        assert!(result.contains("workflow (available on the next model request)"));

        let (result, loaded) =
            search_and_load_tools(&query, &mut active, &request_names, &catalog.deferred)?;
        assert!(loaded.is_empty());
        assert!(result.contains("workflow (available on the next model request)"));

        request_names.insert("workflow".to_owned());
        for query in ["workflow", "multi-stage subagent workflow"] {
            let (result, loaded) = search_and_load_tools(
                &serde_json::json!({"query": query}),
                &mut active,
                &request_names,
                &catalog.deferred,
            )?;
            assert!(
                result.contains("workflow (already available): Run a multi-stage"),
                "{result}"
            );
            assert!(!loaded.iter().any(|name| name == "workflow"));
        }
        assert_eq!(
            active.iter().filter(|tool| tool.name == "workflow").count(),
            1
        );
        Ok(())
    }
}
