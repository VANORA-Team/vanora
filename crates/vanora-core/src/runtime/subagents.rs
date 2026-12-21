//! Discovery and parsing of user- and project-defined subagents.
//!
//! This module only reads definitions. It deliberately does not infer either
//! directory from the environment or create directories; callers choose the
//! directories and the scope explicitly.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

/// Which configured subagent directories to inspect.
///
/// There is no default: the caller must select a scope for each discovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentScope {
    User,
    Project,
    Both,
}

/// Built-in role identifiers available without a definition file.
pub const BUILTIN_AGENT_IDS: [&str; 5] = ["default", "worker", "explorer", "planner", "reviewer"];

/// Where a subagent's effective model came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubagentModelSource {
    Definition,
    Project,
    User,
    Parent,
}

impl SubagentModelSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Definition => "definition",
            Self::Project => "project",
            Self::User => "user",
            Self::Parent => "parent",
        }
    }
}

/// One model selector from settings, tagged with the layer that supplied it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubagentRoleModel {
    pub model: String,
    pub source: SubagentModelSource,
}

/// Settings for built-in and custom subagent roles from `subagents`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubagentModels {
    /// Fallback model for every role.
    pub model: Option<SubagentRoleModel>,
    /// Per-role model overrides keyed by the definition id.
    pub roles: BTreeMap<String, SubagentRoleModel>,
}

/// Effective model for one subagent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedSubagentModel {
    pub model: String,
    pub source: SubagentModelSource,
}

impl SubagentModels {
    /// Update a user role while retaining an effective project override.
    pub fn set_user_role_model(&mut self, role: &str, model: Option<&str>) {
        if self
            .roles
            .get(role)
            .is_some_and(|entry| entry.source == SubagentModelSource::Project)
        {
            return;
        }
        match model {
            Some(model) => {
                self.roles.insert(
                    role.to_owned(),
                    SubagentRoleModel {
                        model: model.to_owned(),
                        source: SubagentModelSource::User,
                    },
                );
            }
            None => {
                self.roles.remove(role);
            }
        }
    }

    /// Resolve a definition's model in precedence order: definition, role,
    /// global, then the parent session model. An explicit `inherit` anywhere
    /// stops at the parent model.
    pub fn resolve(
        &self,
        role: &str,
        definition_model: Option<&str>,
        parent_model: &str,
    ) -> ResolvedSubagentModel {
        if let Some(model) = definition_model
            .map(str::trim)
            .filter(|model| !model.is_empty())
        {
            return resolved_or_parent(model, SubagentModelSource::Definition, parent_model);
        }
        if let Some(entry) = self.roles.get(role) {
            return resolved_or_parent(&entry.model, entry.source, parent_model);
        }
        if let Some(entry) = &self.model {
            return resolved_or_parent(&entry.model, entry.source, parent_model);
        }
        ResolvedSubagentModel {
            model: parent_model.to_owned(),
            source: SubagentModelSource::Parent,
        }
    }
}

fn resolved_or_parent(
    model: &str,
    source: SubagentModelSource,
    parent_model: &str,
) -> ResolvedSubagentModel {
    if model.eq_ignore_ascii_case("inherit") {
        ResolvedSubagentModel {
            model: parent_model.to_owned(),
            source: SubagentModelSource::Parent,
        }
    } else {
        ResolvedSubagentModel {
            model: model.to_owned(),
            source,
        }
    }
}
/// How a subagent's working tree is isolated.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub enum SubagentIsolation {
    #[default]
    Worktree,
    /// Read-only definitions may use the parent working tree directly.
    None,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct SubagentDefinition {
    /// Stable identifier. Currently this is the validated frontmatter `name`.
    pub id: String,
    pub name: String,
    /// Whether this definition is a code-provided built-in role.
    pub builtin: bool,
    pub description: String,
    /// Tool names explicitly listed by the definition.
    pub tools: Vec<String>,
    /// Optional provider model selector.
    pub model: Option<String>,
    pub isolation: SubagentIsolation,
    /// Tool names removed from the resolved allowlist.
    pub disallowed_tools: Vec<String>,
    pub permission_mode: Option<String>,
    pub max_turns: Option<u64>,
    /// Reasoning effort selector, stored as `model_reasoning_effort` in TOML.
    pub effort: Option<String>,
    /// Instructions from `developer_instructions`.
    pub instructions: String,
}

const WORKSPACE_READ_TOOLS: [&str; 6] = ["read", "grep", "find", "ls", "lsp", "lsp_diagnostics"];

fn builtin_agents() -> Vec<SubagentDefinition> {
    vec![
        SubagentDefinition {
            id: "default".to_owned(),
            name: "default".to_owned(),
            builtin: true,
            description: "General-purpose work assigned by the parent, including investigation and implementation.".to_owned(),
            tools: Vec::new(),
            model: None,
            isolation: SubagentIsolation::Worktree,
            disallowed_tools: Vec::new(),
            permission_mode: None,
            max_turns: None,
            effort: None,
            instructions: "Complete the task assigned by the parent. For a bug fix, restore the violated condition at its source across the affected paths within the assignment. Report the changed behavior, verification evidence and any related path outside the assignment. Integration into the parent checkout belongs to the parent.".to_owned(),
        },
        SubagentDefinition {
            id: "worker".to_owned(),
            name: "worker".to_owned(),
            builtin: true,
            description: "Implements a scoped change in the assigned working directory and reports the result to the parent.".to_owned(),
            tools: ["read", "write", "edit", "bash", "write_stdin", "grep", "find", "ls"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            model: None,
            isolation: SubagentIsolation::Worktree,
            disallowed_tools: Vec::new(),
            permission_mode: None,
            max_turns: None,
            effort: None,
            instructions: "Implement the assigned change in the task working directory. For a bug fix, restore the required condition where the program first creates or accepts the invalid state. Cover paths in scope that share that condition and preserve valid behavior. Report changed files, regression evidence and dependencies outside the assignment to the parent.".to_owned(),
        },
        SubagentDefinition {
            id: "explorer".to_owned(),
            name: "explorer".to_owned(),
            builtin: true,
            description: "Read-only investigation of files, callers, tests and execution paths.".to_owned(),
            tools: WORKSPACE_READ_TOOLS
                .into_iter()
                .map(str::to_owned)
                .collect(),
            model: None,
            isolation: SubagentIsolation::None,
            disallowed_tools: Vec::new(),
            permission_mode: None,
            max_turns: None,
            effort: None,
            instructions: "Stay read-only. Trace the real execution path, cite files and symbols, and report constraints or risks needed for downstream decisions. Do not edit files.".to_owned(),
        },
        SubagentDefinition {
            id: "planner".to_owned(),
            name: "planner".to_owned(),
            builtin: true,
            description: "Read-only planning and design advice, including task breakdown and role assignments when useful.".to_owned(),
            tools: WORKSPACE_READ_TOOLS
                .into_iter()
                .map(str::to_owned)
                .collect(),
            model: None,
            isolation: SubagentIsolation::None,
            disallowed_tools: Vec::new(),
            permission_mode: Some("read-only".to_owned()),
            max_turns: None,
            effort: None,
            instructions: concat!(
                "Develop or revise a plan for the assigned objective. Stay read-only and ground the plan in relevant workspace evidence. ",
                "Address constraints, assumptions, alternatives, trade-offs, steps, verification and rollback as the assignment calls for. ",
                "Call out open decisions or information the parent needs. For a bug fix, identify the required behavior and where it can first be violated. ",
                "When delegation helps, propose concrete tasks for the available roles. Specify prerequisites, safe parallel work, shared interfaces, edit ownership, deliverables and acceptance criteria. ",
                "Explain how the parent can integrate the results. Match the level of detail and output format to the assignment.",
            ).to_owned(),
        },
        SubagentDefinition {
            id: "reviewer".to_owned(),
            name: "reviewer".to_owned(),
            builtin: true,
            description: "Read-only review of a diff or branch for correctness, regressions and missing tests.".to_owned(),
            tools: ["read", "grep", "find", "ls"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            model: None,
            isolation: SubagentIsolation::Worktree,
            disallowed_tools: Vec::new(),
            permission_mode: None,
            max_turns: None,
            effort: None,
            instructions: "Review without editing. Lead with concrete correctness, regression and missing-test findings. For a bug fix: What prevents the invalid state, and can another affected path still reach it? Does the change eliminate a special case or add an exception for the reported example? Which regression test fails for the original defect when only the fix is removed, and what observed result supports that conclusion? Distinguish verified evidence from missing evidence. Avoid style-only comments.".to_owned(),
        },
    ]
}

/// Read TOML subagent definitions from the explicitly supplied directories.
///
/// Built-in roles are always included. Files are non-recursively discovered by
/// the `.toml` extension and returned in ID order. User definitions replace
/// built-in roles with the same ID; in [`AgentScope::Both`], project definitions
/// replace user definitions. Duplicate IDs within either individual scope are
/// errors.
pub fn discover_agents(
    user_dir: impl AsRef<Path>,
    project_dir: impl AsRef<Path>,
    scope: AgentScope,
) -> Result<Vec<SubagentDefinition>> {
    discover_agents_with_extras(user_dir, project_dir, scope, &[])
}

/// Read `.toml` and frontmatter `.md` subagent definitions from user, project, and
/// plugin-contributed `extra_paths`.
pub fn discover_agents_with_extras(
    user_dir: impl AsRef<Path>,
    project_dir: impl AsRef<Path>,
    scope: AgentScope,
    extra_paths: &[PathBuf],
) -> Result<Vec<SubagentDefinition>> {
    let (definitions, _) = discover_agent_catalog_with_extras(
        user_dir.as_ref(),
        project_dir.as_ref(),
        scope,
        extra_paths,
    )?;
    Ok(definitions.into_values().collect())
}

/// Load definitions and track project provenance from the same filesystem read.
/// Build the authoritative role catalog used by settings pages and session RPC.
///
/// `parent_provider` and `parent_model` are `None` for a settings page that has
/// no live session. In that case a bare model selector has no resolved model
/// identity yet; the UI shows it as following the future parent session.
pub fn build_subagent_catalog(
    user_dir: &Path,
    project_dir: &Path,
    scope: AgentScope,
    extra_paths: &[PathBuf],
    models: &SubagentModels,
    parent_provider: Option<&str>,
    parent_model: Option<&str>,
    workspace_trusted: bool,
) -> Result<crate::protocol::SubagentsCatalog> {
    build_subagent_catalog_with_resolved(
        user_dir,
        project_dir,
        scope,
        extra_paths,
        models,
        parent_provider,
        parent_model,
        workspace_trusted,
        None,
    )
}

/// Like [`build_subagent_catalog`], but lets a live session supply the model
/// identity actually selected by its provider-aware resolver, including a
/// fallback to the parent model when a saved selector is unavailable.
pub fn build_subagent_catalog_with_resolved(
    user_dir: &Path,
    project_dir: &Path,
    scope: AgentScope,
    extra_paths: &[PathBuf],
    models: &SubagentModels,
    parent_provider: Option<&str>,
    parent_model: Option<&str>,
    workspace_trusted: bool,
    resolved_models: Option<
        &BTreeMap<
            String,
            (
                crate::protocol::ResolvedSubagentModelInfo,
                String,
                Option<String>,
            ),
        >,
    >,
) -> Result<crate::protocol::SubagentsCatalog> {
    use crate::protocol::{ResolvedSubagentModelInfo, SubagentRoleInfo, SubagentsCatalog};
    use sha2::{Digest, Sha256};

    let (definitions, origins, _) =
        discover_agent_catalog_with_origins(user_dir, project_dir, scope, extra_paths)?;
    let parent = parent_model.unwrap_or_default();
    let mut roles = Vec::with_capacity(definitions.len());
    for (id, definition) in definitions {
        let origin = origins.get(&id).cloned().unwrap_or_else(|| {
            if definition.builtin {
                "builtin"
            } else {
                "user"
            }
            .to_owned()
        });
        let resolved = models.resolve(&id, definition.model.as_deref(), parent);
        let configured = if id == "default" {
            models.model.as_ref().or_else(|| models.roles.get(&id))
        } else {
            models.roles.get(&id)
        }
        .map(|entry| entry.model.clone())
        .filter(|model| !model.trim().is_empty() && !model.eq_ignore_ascii_case("inherit"));
        let selected = (!resolved.model.trim().is_empty()).then(|| resolved.model.clone());
        let (resolved_model, effective_source, fallback_reason) =
            if let Some((model, source, fallback)) =
                resolved_models.and_then(|models| models.get(&id))
            {
                (Some(model.clone()), source.clone(), fallback.clone())
            } else {
                let resolved_model = selected.as_deref().and_then(|selector| {
                    if let Some((provider, model_id)) = selector.split_once('/')
                        && !provider.is_empty()
                        && !model_id.is_empty()
                    {
                        Some(ResolvedSubagentModelInfo {
                            provider: provider.to_owned(),
                            model_id: model_id.to_owned(),
                        })
                    } else {
                        parent_provider.map(|provider| ResolvedSubagentModelInfo {
                            provider: provider.to_owned(),
                            model_id: selector.to_owned(),
                        })
                    }
                });
                (
                    resolved_model,
                    resolved.source.label().to_owned(),
                    (parent_model.is_none() && resolved.model.trim().is_empty())
                        .then(|| "parent_unknown".to_owned()),
                )
            };
        let (availability, reason) = if origin == "project" && !workspace_trusted {
            (
                "unavailable".to_owned(),
                Some("workspace_not_trusted".to_owned()),
            )
        } else if origin == "project" {
            (
                "needs_confirmation".to_owned(),
                Some("project_role_confirmation".to_owned()),
            )
        } else {
            ("available".to_owned(), None)
        };
        roles.push(SubagentRoleInfo {
            id: id.clone(),
            name: definition.name.clone(),
            description: definition.description.clone(),
            origin: origin.clone(),
            origin_detail: None,
            availability,
            reason,
            selectable: id != "default",
            editable: !matches!(origin.as_str(), "project"),
            user_configured_model: configured,
            definition_model: definition.model.clone(),
            selected_model: selected,
            source: resolved.source.label().to_owned(),
            resolved_model,
            effective_source,
            fallback_reason,
            tools: definition.tools.clone(),
            permission_mode: definition.permission_mode.clone(),
            isolation: match definition.isolation {
                SubagentIsolation::Worktree => "worktree".to_owned(),
                SubagentIsolation::None => "none".to_owned(),
            },
        });
    }
    let global_model = models
        .model
        .as_ref()
        .map(|entry| entry.model.trim().to_owned())
        .filter(|model| !model.is_empty() && !model.eq_ignore_ascii_case("inherit"));
    let global_source = models
        .model
        .as_ref()
        .map(|entry| entry.source.label().to_owned())
        .unwrap_or_else(|| "parent".to_owned());
    let mut catalog = SubagentsCatalog {
        workspace_trusted,
        global_model,
        global_source,
        roles,
        revision: String::new(),
    };
    let encoded = serde_json::to_vec(&catalog)?;
    catalog.revision = Sha256::digest(encoded)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Ok(catalog)
}

#[cfg(test)]
pub(crate) fn discover_agent_catalog(
    user_dir: &Path,
    project_dir: &Path,
    scope: AgentScope,
) -> Result<(BTreeMap<String, SubagentDefinition>, HashSet<String>)> {
    discover_agent_catalog_with_extras(user_dir, project_dir, scope, &[])
}

/// Discover definitions together with the winning layer for each role.
///
/// The order is the same as [`discover_agent_catalog_with_extras`]: built-in,
/// plugin, user, then project definitions override earlier layers. The origin
/// is retained separately so clients never have to infer it from a file name.
pub fn discover_agent_catalog_with_origins(
    user_dir: &Path,
    project_dir: &Path,
    scope: AgentScope,
    extra_paths: &[PathBuf],
) -> Result<(
    BTreeMap<String, SubagentDefinition>,
    BTreeMap<String, String>,
    HashSet<String>,
)> {
    let mut definitions = builtin_agents()
        .into_iter()
        .map(|definition| (definition.id.clone(), definition))
        .collect::<BTreeMap<_, _>>();
    let mut origins = definitions
        .keys()
        .map(|id| (id.clone(), "builtin".to_owned()))
        .collect::<BTreeMap<_, _>>();

    if matches!(scope, AgentScope::User | AgentScope::Both) {
        for extra in extra_paths {
            let paths = if extra.is_file() {
                vec![extra.clone()]
            } else if extra.is_dir() {
                let mut paths = fs::read_dir(extra)
                    .with_context(|| format!("list plugin subagent directory {}", extra.display()))?
                    .map(|entry| entry.map(|entry| entry.path()))
                    .collect::<std::io::Result<Vec<_>>>()
                    .with_context(|| {
                        format!("list plugin subagent directory {}", extra.display())
                    })?;
                paths.sort();
                paths
            } else {
                Vec::new()
            };
            for path in paths {
                if !path.is_file() {
                    continue;
                }
                let Some(definition) = parse_definition_any(&path)? else {
                    continue;
                };
                let id = definition.id.clone();
                origins.insert(id.clone(), "plugin".to_owned());
                definitions.insert(id, definition);
            }
        }
        read_scope_with_origins(user_dir, "user", &mut definitions, &mut origins)?;
    }

    let mut project_definitions = BTreeMap::new();
    let mut project_origins = BTreeMap::new();
    if !project_dir.as_os_str().is_empty()
        && matches!(scope, AgentScope::Project | AgentScope::Both)
    {
        read_scope_with_origins(
            project_dir,
            "project",
            &mut project_definitions,
            &mut project_origins,
        )?;
    }
    let project_ids = project_definitions.keys().cloned().collect();
    for (id, definition) in project_definitions {
        origins.insert(id.clone(), "project".to_owned());
        definitions.insert(id, definition);
    }
    Ok((definitions, origins, project_ids))
}

fn read_scope_with_origins(
    directory: &Path,
    origin: &str,
    definitions: &mut BTreeMap<String, SubagentDefinition>,
    origins: &mut BTreeMap<String, String>,
) -> Result<()> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("read subagent directory {}", directory.display()));
        }
    };
    let mut paths = entries
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("list subagent directory {}", directory.display()))?;
    paths.sort();
    let mut source_paths = BTreeMap::<String, PathBuf>::new();
    for path in paths {
        if !path.is_file() {
            continue;
        }
        let Some(definition) = parse_definition_any(&path)? else {
            continue;
        };
        if let Some(previous_path) = source_paths.get(&definition.id) {
            bail!(
                "duplicate subagent id {:?} in {} and {}",
                definition.id,
                previous_path.display(),
                path.display()
            );
        }
        source_paths.insert(definition.id.clone(), path);
        origins.insert(definition.id.clone(), origin.to_owned());
        definitions.insert(definition.id.clone(), definition);
    }
    Ok(())
}

pub(crate) fn discover_agent_catalog_with_extras(
    user_dir: &Path,
    project_dir: &Path,
    scope: AgentScope,
    extra_paths: &[PathBuf],
) -> Result<(BTreeMap<String, SubagentDefinition>, HashSet<String>)> {
    let mut definitions = builtin_agents()
        .into_iter()
        .map(|definition| (definition.id.clone(), definition))
        .collect::<BTreeMap<_, _>>();

    if matches!(scope, AgentScope::User | AgentScope::Both) {
        read_extra_paths(extra_paths, &mut definitions)?;
        read_scope(user_dir, &mut definitions)?;
    }

    let mut project_definitions = BTreeMap::new();
    if !project_dir.as_os_str().is_empty()
        && matches!(scope, AgentScope::Project | AgentScope::Both)
    {
        read_scope(project_dir, &mut project_definitions)?;
    }
    let project_ids = project_definitions.keys().cloned().collect();
    definitions.extend(project_definitions);
    Ok((definitions, project_ids))
}

fn read_extra_paths(
    extra_paths: &[PathBuf],
    definitions: &mut BTreeMap<String, SubagentDefinition>,
) -> Result<()> {
    for extra in extra_paths {
        if extra.is_file() {
            if let Some(def) = parse_definition_any(extra)? {
                definitions.insert(def.id.clone(), def);
            }
        } else if extra.is_dir() {
            read_scope(extra, definitions)?;
        }
    }
    Ok(())
}

fn read_scope(
    directory: &Path,
    definitions: &mut BTreeMap<String, SubagentDefinition>,
) -> Result<()> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("read subagent directory {}", directory.display()));
        }
    };

    let mut paths = entries
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("list subagent directory {}", directory.display()))?;
    paths.sort();
    let mut source_paths = BTreeMap::<String, PathBuf>::new();

    for path in paths {
        if !path.is_file() {
            continue;
        }
        let Some(definition) = parse_definition_any(&path)? else {
            continue;
        };
        if let Some(previous_path) = source_paths.get(&definition.id) {
            bail!(
                "duplicate subagent id {:?} in {} and {}",
                definition.id,
                previous_path.display(),
                path.display()
            );
        }
        source_paths.insert(definition.id.clone(), path);
        definitions.insert(definition.id.clone(), definition);
    }

    Ok(())
}

fn parse_isolation(value: Option<&str>, path: &Path) -> Result<SubagentIsolation> {
    match value.map(str::trim) {
        None | Some("") | Some("worktree") => Ok(SubagentIsolation::Worktree),
        Some("none") => Ok(SubagentIsolation::None),
        Some(other) => bail!(
            "invalid subagent isolation {other:?} in {}; expected `worktree` or `none`",
            path.display()
        ),
    }
}

/// `isolation: none` is only allowed for a non-empty, fully read-only tool set.
pub fn validate_definition_isolation(definition: &SubagentDefinition) -> Result<()> {
    if definition.isolation != SubagentIsolation::None {
        return Ok(());
    }
    if definition.tools.is_empty() {
        bail!(
            "subagent {:?} uses isolation `none` but does not list tools; list only read-only tools",
            definition.id
        );
    }
    const READ_ONLY: &[&str] = &[
        "read",
        "grep",
        "find",
        "ls",
        "lsp",
        "lsp_diagnostics",
        "web_fetch",
        "web_search",
    ];
    if let Some(tool) = definition
        .tools
        .iter()
        .find(|tool| !READ_ONLY.contains(&tool.as_str()))
    {
        bail!(
            "subagent {:?} uses isolation `none` with non-read-only tool {tool:?}",
            definition.id
        );
    }
    Ok(())
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentToml {
    name: String,
    description: String,
    #[serde(default)]
    tools: Vec<String>,
    #[serde(default)]
    disallowed_tools: Vec<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    model_reasoning_effort: Option<String>,
    #[serde(default)]
    permission_mode: Option<String>,
    #[serde(default)]
    max_turns: Option<u64>,
    #[serde(default)]
    isolation: Option<String>,
    #[serde(default)]
    developer_instructions: String,
}

fn parse_definition_any(path: &Path) -> Result<Option<SubagentDefinition>> {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("toml") => parse_definition(path).map(Some),
        Some("md") => parse_markdown_definition(path),
        _ => Ok(None),
    }
}

fn parse_markdown_definition(path: &Path) -> Result<Option<SubagentDefinition>> {
    use yaml_rust2::Yaml;

    let source = fs::read_to_string(path)
        .with_context(|| format!("read subagent markdown definition {}", path.display()))?;
    let (frontmatter, body) = crate::runtime::prompt_templates::parse_markdown_resource(&source)
        .with_context(|| format!("parse subagent markdown frontmatter {}", path.display()))?;
    let Yaml::Hash(map) = frontmatter else {
        // Plain documentation Markdown without a YAML frontmatter mapping is ignored.
        return Ok(None);
    };

    let get_str = |keys: &[&str]| -> Option<String> {
        for key in keys {
            if let Some(val) = map.get(&Yaml::String((*key).to_owned()))
                && let Some(s) = val.as_str()
            {
                return Some(s.trim().to_owned());
            }
        }
        None
    };

    let get_str_list = |keys: &[&str]| -> Result<Vec<String>> {
        for key in keys {
            if let Some(val) = map.get(&Yaml::String((*key).to_owned())) {
                return match val {
                    Yaml::Null => Ok(Vec::new()),
                    Yaml::String(csv) => Ok(csv
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect()),
                    Yaml::Array(items) => {
                        let mut out = Vec::with_capacity(items.len());
                        for item in items {
                            let s = item.as_str().ok_or_else(|| {
                                anyhow::anyhow!(
                                    "subagent field '{key}' in {} must contain strings",
                                    path.display()
                                )
                            })?;
                            let trimmed = s.trim();
                            if !trimmed.is_empty() {
                                out.push(trimmed.to_owned());
                            }
                        }
                        Ok(out)
                    }
                    _ => bail!(
                        "subagent field '{key}' in {} must be a list of strings",
                        path.display()
                    ),
                };
            }
        }
        Ok(Vec::new())
    };

    let fallback_stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    let name = get_str(&["name"]).unwrap_or(fallback_stem);
    if name.is_empty() {
        bail!(
            "subagent definition {} is missing a non-empty name",
            path.display()
        );
    }
    validate_name(&name).with_context(|| format!("invalid subagent name in {}", path.display()))?;

    let description = get_str(&["description"]).unwrap_or_default();
    if description.is_empty() {
        bail!(
            "subagent definition {} is missing a non-empty description",
            path.display()
        );
    }

    let max_turns = match map
        .get(&Yaml::String("max_turns".to_owned()))
        .or_else(|| map.get(&Yaml::String("maxTurns".to_owned())))
    {
        None | Some(Yaml::Null) => None,
        Some(Yaml::Integer(n)) if *n > 0 => Some(*n as u64),
        Some(_) => bail!(
            "subagent definition {} must set max_turns to a positive integer",
            path.display()
        ),
    };

    let permission_mode = get_str(&["permission_mode", "permissionMode"]);
    if let Some(mode) = permission_mode.as_deref()
        && !matches!(mode, "default" | "accept-edits" | "plan" | "read-only")
    {
        bail!(
            "subagent definition {} has unsupported permission_mode {mode:?}; expected default, accept-edits, plan, or read-only",
            path.display()
        );
    }

    let effort = get_str(&["model_reasoning_effort", "effort"]);
    if let Some(eff) = effort.as_deref()
        && !matches!(eff, "minimal" | "low" | "medium" | "high" | "xhigh" | "max")
    {
        bail!(
            "subagent definition {} has unsupported model_reasoning_effort {eff:?}; expected minimal, low, medium, high, xhigh, or max",
            path.display()
        );
    }

    let isolation_raw = get_str(&["isolation"]);
    let instructions = if !body.trim().is_empty() {
        body.trim().to_owned()
    } else {
        get_str(&["developer_instructions", "developerInstructions"]).unwrap_or_default()
    };

    Ok(Some(SubagentDefinition {
        id: name.clone(),
        name,
        builtin: false,
        description,
        tools: get_str_list(&["tools"])?,
        model: get_str(&["model"]).filter(|m| !m.is_empty()),
        isolation: parse_isolation(isolation_raw.as_deref(), path)?,
        disallowed_tools: get_str_list(&["disallowed_tools", "disallowedTools"])?,
        permission_mode,
        max_turns,
        effort,
        instructions,
    }))
}

fn parse_definition(path: &Path) -> Result<SubagentDefinition> {
    let source = fs::read_to_string(path)
        .with_context(|| format!("read subagent definition {}", path.display()))?;
    let fields: AgentToml = toml::from_str(&source)
        .with_context(|| format!("parse subagent definition {}", path.display()))?;
    let name = fields.name.trim().to_owned();
    if name.is_empty() {
        bail!(
            "subagent definition {} is missing a non-empty name",
            path.display()
        );
    }
    validate_name(&name).with_context(|| format!("invalid subagent name in {}", path.display()))?;
    if fields.max_turns == Some(0) {
        bail!(
            "subagent definition {} must set max_turns above zero",
            path.display()
        );
    }
    let description = fields.description.trim().to_owned();
    if description.is_empty() {
        bail!(
            "subagent definition {} is missing a non-empty description",
            path.display()
        );
    }

    if let Some(mode) = fields.permission_mode.as_deref()
        && !matches!(mode, "default" | "accept-edits" | "plan" | "read-only")
    {
        bail!(
            "subagent definition {} has unsupported permission_mode {mode:?}; expected default, accept-edits, plan, or read-only",
            path.display()
        );
    }
    if let Some(effort) = fields.model_reasoning_effort.as_deref()
        && !matches!(
            effort,
            "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
        )
    {
        bail!(
            "subagent definition {} has unsupported model_reasoning_effort {effort:?}; expected minimal, low, medium, high, xhigh, or max",
            path.display()
        );
    }

    Ok(SubagentDefinition {
        id: name.clone(),
        name,
        builtin: false,
        description,
        tools: fields.tools,
        model: fields.model.filter(|model| !model.trim().is_empty()),
        isolation: parse_isolation(fields.isolation.as_deref(), path)?,
        disallowed_tools: fields.disallowed_tools,
        permission_mode: fields.permission_mode,
        max_turns: fields.max_turns,
        effort: fields.model_reasoning_effort,
        instructions: fields.developer_instructions.trim().to_owned(),
    })
}

fn validate_name(name: &str) -> Result<()> {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        bail!("name must not be empty");
    };
    if !first.is_ascii_lowercase() && !first.is_ascii_digit() {
        bail!("name must start with a lowercase ASCII letter or digit");
    }
    if !chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-' || ch == '_') {
        bail!("name may contain only lowercase ASCII letters, digits, `-`, and `_`");
    }
    Ok(())
}

pub const MAX_SUBAGENT_CATALOG_CHARS: usize = 4_000;

/// Render the configured agents as a compact system-prompt block. The model
/// chooses a subagent by matching these descriptions to the task.
pub fn available_subagents_prompt(definitions: &[SubagentDefinition]) -> String {
    if definitions.is_empty() {
        return String::new();
    }
    let closing = "</available_subagents>";
    let mut output = String::from("<available_subagents>\n");
    let mut truncated = false;
    for definition in definitions {
        let description = one_line(&definition.description, 240);
        let line = format!("- {}: {}\n", definition.id, description);
        if output.len() + line.len() + closing.len() > MAX_SUBAGENT_CATALOG_CHARS {
            truncated = true;
            break;
        }
        output.push_str(&line);
    }
    if truncated {
        output.push_str("- ... more agents; call list_agents\n");
    }
    output.push_str(closing);
    output
}

/// Remove the catalog block before a child agent receives the parent prompt.
pub fn strip_subagent_catalog(prompt: &str) -> String {
    let Some(start) = prompt.find("<available_subagents>") else {
        return prompt.to_owned();
    };
    let Some(relative_end) = prompt[start..].find("</available_subagents>") else {
        return prompt.to_owned();
    };
    let end = start + relative_end + "</available_subagents>".len();
    let before = prompt[..start].trim_end();
    let after = prompt[end..].trim_start();
    [before, after]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn one_line(text: &str, max_chars: usize) -> String {
    let mut output = String::new();
    for word in text.split_whitespace() {
        if !output.is_empty() {
            output.push(' ');
        }
        output.push_str(word);
    }
    if output.chars().count() > max_chars {
        let mut truncated = output
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect::<String>();
        truncated.push('\u{2026}');
        truncated
    } else {
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_agent(directory: &Path, name: &str, description: &str) -> Result<()> {
        fs::create_dir_all(directory)?;
        fs::write(
            directory.join(format!("{name}.toml")),
            format!(
                "name = \"{name}\"\ndescription = \"{description}\"\ntools = [\"read\"]\ndeveloper_instructions = \"Instructions\"\n"
            ),
        )?;
        Ok(())
    }

    #[test]
    fn builtins_are_available_in_every_scope() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let user = directory.path().join("user");
        let project = directory.path().join("project");
        for scope in [AgentScope::User, AgentScope::Project, AgentScope::Both] {
            let definitions = discover_agents(&user, &project, scope)?;
            assert!(definitions.iter().all(|definition| definition.builtin));
            let mut ids = definitions
                .iter()
                .map(|definition| definition.id.as_str())
                .collect::<Vec<_>>();
            ids.sort_unstable();
            let mut expected = BUILTIN_AGENT_IDS.to_vec();
            expected.sort_unstable();
            assert_eq!(ids, expected);
        }
        Ok(())
    }

    #[test]
    fn user_and_project_definitions_override_builtins() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let user = directory.path().join("user");
        let project = directory.path().join("project");
        write_agent(&user, "worker", "user worker")?;
        write_agent(&project, "worker", "project worker")?;

        let definitions = discover_agents(&user, &project, AgentScope::Both)?;
        let worker = definitions
            .iter()
            .find(|definition| definition.id == "worker")
            .expect("worker definition");
        assert_eq!(worker.description, "project worker");
        assert!(!worker.builtin);

        let definitions = discover_agents(&user, &project, AgentScope::User)?;
        let worker = definitions
            .iter()
            .find(|definition| definition.id == "worker")
            .expect("worker definition");
        assert_eq!(worker.description, "user worker");
        assert!(!worker.builtin);
        Ok(())
    }

    #[test]
    fn model_resolution_prefers_definition_role_global_parent() {
        let models = SubagentModels {
            model: Some(SubagentRoleModel {
                model: "global/model".to_owned(),
                source: SubagentModelSource::User,
            }),
            roles: BTreeMap::from([(
                "worker".to_owned(),
                SubagentRoleModel {
                    model: "role/model".to_owned(),
                    source: SubagentModelSource::Project,
                },
            )]),
        };

        assert_eq!(
            models.resolve("worker", Some("definition/model"), "parent/model"),
            ResolvedSubagentModel {
                model: "definition/model".to_owned(),
                source: SubagentModelSource::Definition,
            }
        );
        assert_eq!(
            models.resolve("worker", None, "parent/model"),
            ResolvedSubagentModel {
                model: "role/model".to_owned(),
                source: SubagentModelSource::Project,
            }
        );
        assert_eq!(
            models.resolve("reviewer", None, "parent/model"),
            ResolvedSubagentModel {
                model: "global/model".to_owned(),
                source: SubagentModelSource::User,
            }
        );
        assert_eq!(
            SubagentModels::default().resolve("worker", None, "parent/model"),
            ResolvedSubagentModel {
                model: "parent/model".to_owned(),
                source: SubagentModelSource::Parent,
            }
        );
        assert_eq!(
            SubagentModels::default().resolve("worker", Some("inherit"), "parent/model"),
            ResolvedSubagentModel {
                model: "parent/model".to_owned(),
                source: SubagentModelSource::Parent,
            }
        );
    }
    #[test]
    fn isolation_none_requires_read_only_tools() {
        let mut definition = builtin_agents().pop().expect("a built-in");
        definition.isolation = SubagentIsolation::None;
        assert!(validate_definition_isolation(&definition).is_ok());
        definition.tools = vec![
            "read".to_owned(),
            "web_fetch".to_owned(),
            "web_search".to_owned(),
        ];
        assert!(validate_definition_isolation(&definition).is_ok());
        definition.tools.push("write".to_owned());
        assert!(validate_definition_isolation(&definition).is_err());
        definition.tools = Vec::new();
        assert!(validate_definition_isolation(&definition).is_err());
    }

    #[test]
    fn rejects_unknown_and_invalid_fields() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let user = directory.path().join("user");
        fs::create_dir_all(&user)?;
        fs::write(
            user.join("typo.toml"),
            "name = \"typo\"\ndescription = \"x\"\nbackgroud = true\n",
        )?;
        assert!(
            discover_agents(&user, directory.path().join("project"), AgentScope::User).is_err()
        );
        fs::write(
            user.join("mode.toml"),
            "name = \"mode\"\ndescription = \"x\"\npermission_mode = \"yolo\"\n",
        )?;
        assert!(
            discover_agents(&user, directory.path().join("project"), AgentScope::User).is_err()
        );
        Ok(())
    }

    #[test]
    fn catalog_lists_builtins_one_line_each() {
        let builtins = builtin_agents();
        for definition in &builtins {
            validate_definition_isolation(definition).expect("valid built-in isolation");
        }
        let explorer = builtins
            .iter()
            .find(|definition| definition.id == "explorer")
            .expect("explorer");
        assert_eq!(explorer.isolation, SubagentIsolation::None);
        assert!(explorer.tools.iter().any(|tool| tool == "lsp"));
        assert!(explorer.tools.iter().any(|tool| tool == "lsp_diagnostics"));

        let catalog = available_subagents_prompt(&builtins);
        assert!(catalog.starts_with("<available_subagents>"));
        assert!(catalog.ends_with("</available_subagents>"));
        let lines = catalog.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), builtins.len() + 2);
        for definition in &builtins {
            let marker = format!("- {}:", definition.id);
            assert_eq!(
                lines
                    .iter()
                    .filter(|line| line.starts_with(&marker))
                    .count(),
                1,
                "{} is listed once",
                definition.id
            );
        }
    }

    #[test]
    fn catalog_reports_origin_availability_and_resolved_models() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let user = directory.path().join("user");
        let project = directory.path().join("project");
        write_agent(&user, "planner", "user planner")?;
        write_agent(&user, "custom", "custom role")?;
        write_agent(&project, "worker", "project worker")?;

        let models = SubagentModels {
            model: None,
            roles: BTreeMap::from([(
                "custom".to_owned(),
                SubagentRoleModel {
                    model: "gone/model".to_owned(),
                    source: SubagentModelSource::User,
                },
            )]),
        };
        let untrusted = build_subagent_catalog(
            &user,
            &project,
            AgentScope::User,
            &[],
            &models,
            Some("openai"),
            Some("gpt-4o-mini"),
            false,
        )?;
        let planner = untrusted
            .roles
            .iter()
            .find(|role| role.id == "planner")
            .expect("planner");
        assert_eq!(planner.origin, "user");
        assert_eq!(planner.availability, "available");
        let worker = untrusted
            .roles
            .iter()
            .find(|role| role.id == "worker")
            .expect("builtin worker");
        assert_eq!(worker.origin, "builtin");

        let resolved = BTreeMap::from([(
            "custom".to_owned(),
            (
                crate::protocol::ResolvedSubagentModelInfo {
                    provider: "openai".to_owned(),
                    model_id: "gpt-4o-mini".to_owned(),
                },
                "parent".to_owned(),
                Some("model_unavailable".to_owned()),
            ),
        )]);
        let trusted = build_subagent_catalog_with_resolved(
            &user,
            &project,
            AgentScope::Both,
            &[],
            &models,
            Some("openai"),
            Some("gpt-4o-mini"),
            true,
            Some(&resolved),
        )?;
        let worker = trusted
            .roles
            .iter()
            .find(|role| role.id == "worker")
            .expect("worker");
        assert_eq!(worker.origin, "project");
        assert_eq!(worker.availability, "needs_confirmation");
        assert_eq!(worker.reason.as_deref(), Some("project_role_confirmation"));
        let custom = trusted
            .roles
            .iter()
            .find(|role| role.id == "custom")
            .expect("custom");
        assert_eq!(custom.effective_source, "parent");
        assert_eq!(custom.fallback_reason.as_deref(), Some("model_unavailable"));
        assert_eq!(
            custom
                .resolved_model
                .as_ref()
                .map(|model| model.model_id.as_str()),
            Some("gpt-4o-mini")
        );
        assert!(!trusted.revision.is_empty());
        Ok(())
    }

    #[test]
    fn catalog_collapses_multiline_descriptions_and_respects_budget() {
        let definitions = (0..20)
            .map(|index| SubagentDefinition {
                id: format!("agent-{index}"),
                name: format!("agent-{index}"),
                builtin: false,
                description: format!("first line\nsecond line {}", "x".repeat(400)),
                tools: Vec::new(),
                model: None,
                isolation: SubagentIsolation::Worktree,
                disallowed_tools: Vec::new(),
                permission_mode: None,
                max_turns: None,
                effort: None,
                instructions: String::new(),
            })
            .collect::<Vec<_>>();
        let catalog = available_subagents_prompt(&definitions);
        assert!(catalog.chars().count() <= MAX_SUBAGENT_CATALOG_CHARS);
        assert!(catalog.starts_with("<available_subagents>"));
        assert!(catalog.ends_with("</available_subagents>"));
        // A description that spans lines still takes one line, and every
        // remaining line is an agent entry or the closing tag.
        let lines = catalog.lines().collect::<Vec<_>>();
        assert!(lines.iter().all(|line| {
            *line == "<available_subagents>"
                || *line == "</available_subagents>"
                || line.starts_with("- ")
        }));
        let listed = lines
            .iter()
            .filter(|line| line.starts_with("- agent-"))
            .count();
        assert!(listed > 0);
        assert!(
            listed < definitions.len(),
            "the catalog stops at its budget"
        );
    }
}
