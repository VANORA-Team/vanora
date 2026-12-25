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
pub const BUILTIN_AGENT_IDS: [&str; 5] = ["general", "worker", "explorer", "planner", "reviewer"];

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
        match model.map(str::trim).filter(|model| !model.is_empty()) {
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
        if let Some(entry) = self
            .roles
            .get(role)
            .filter(|entry| !entry.model.trim().is_empty())
        {
            return resolved_or_parent(entry.model.trim(), entry.source, parent_model);
        }
        if let Some(entry) = self
            .model
            .as_ref()
            .filter(|entry| !entry.model.trim().is_empty())
        {
            return resolved_or_parent(entry.model.trim(), entry.source, parent_model);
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
    let model = model.trim();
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
/// Optional working-tree isolation declared on a subagent definition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum SubagentIsolation {
    None,
    Worktree,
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
    /// Optional isolation constraint declared by a custom definition. Built-in
    /// roles leave this unset; callers always choose `direct` or `worktree` per task.
    pub isolation: Option<SubagentIsolation>,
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
            id: "general".to_owned(),
            name: "general".to_owned(),
            builtin: true,
            description: "All-capable general-purpose subagent with the full parent toolset for end-to-end objectives, cross-stage work, builds, packaging, testing, runtime or external-tool operations, or any delegated task."
                .to_owned(),
            tools: Vec::new(),
            model: None,
            isolation: None,
            disallowed_tools: Vec::new(),
            permission_mode: None,
            max_turns: None,
            effort: None,
            instructions: String::new(),
        },
        SubagentDefinition {
            id: "worker".to_owned(),
            name: "worker".to_owned(),
            builtin: true,
            description: "Implements a scoped change in the assigned working directory and reports the result to the parent.".to_owned(),
            tools: [
                "read",
                "write",
                "edit",
                "bash",
                "ps",
                "write_stdin",
                "grep",
                "find",
                "ls",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            model: None,
            isolation: None,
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
            isolation: None,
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
            isolation: None,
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
            isolation: None,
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
    let discovered = discover_catalog(user_dir.as_ref(), project_dir.as_ref(), scope, &[], false)?;
    Ok(discovered.definitions.into_values().collect())
}

/// Read `.toml` and frontmatter `.md` subagent definitions from user, project, and
/// plugin-contributed `extra_paths`.
///
/// Invalid definition files are skipped with a warning so one bad file cannot
/// hide every other role. Duplicate IDs within one scope keep the first sorted
/// file and report a warning; use [`discover_agents`] for strict parsing.
pub fn discover_agents_with_extras(
    user_dir: impl AsRef<Path>,
    project_dir: impl AsRef<Path>,
    scope: AgentScope,
    extra_paths: &[PathBuf],
) -> Result<Vec<SubagentDefinition>> {
    let discovered = discover_catalog(
        user_dir.as_ref(),
        project_dir.as_ref(),
        scope,
        extra_paths,
        true,
    )?;
    Ok(discovered.definitions.into_values().collect())
}

struct DiscoveredCatalog {
    definitions: BTreeMap<String, SubagentDefinition>,
    origins: BTreeMap<String, String>,
    project_ids: HashSet<String>,
}

fn discover_catalog(
    user_dir: &Path,
    project_dir: &Path,
    scope: AgentScope,
    extra_paths: &[PathBuf],
    tolerant: bool,
) -> Result<DiscoveredCatalog> {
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
            read_extra_path_into(extra, &mut definitions, &mut origins, tolerant)?;
        }
        read_scope_into(user_dir, "user", &mut definitions, &mut origins, tolerant)?;
    }

    let mut project_definitions = BTreeMap::new();
    let mut project_origins = BTreeMap::new();
    if !project_dir.as_os_str().is_empty()
        && matches!(scope, AgentScope::Project | AgentScope::Both)
    {
        read_scope_into(
            project_dir,
            "project",
            &mut project_definitions,
            &mut project_origins,
            tolerant,
        )?;
    }
    let project_ids = project_definitions.keys().cloned().collect();
    for (id, definition) in project_definitions {
        origins.insert(id.clone(), "project".to_owned());
        definitions.insert(id, definition);
    }
    Ok(DiscoveredCatalog {
        definitions,
        origins,
        project_ids,
    })
}

fn read_extra_path_into(
    extra: &Path,
    definitions: &mut BTreeMap<String, SubagentDefinition>,
    origins: &mut BTreeMap<String, String>,
    tolerant: bool,
) -> Result<()> {
    if extra.is_file() {
        if let Some(definition) = load_definition_file(extra, tolerant)? {
            origins.insert(definition.id.clone(), "plugin".to_owned());
            definitions.insert(definition.id.clone(), definition);
        }
    } else if extra.is_dir() {
        for path in list_definition_files(extra, "plugin subagent directory")? {
            if let Some(definition) = load_definition_file(&path, tolerant)? {
                origins.insert(definition.id.clone(), "plugin".to_owned());
                definitions.insert(definition.id.clone(), definition);
            }
        }
    }
    Ok(())
}

fn read_scope_into(
    directory: &Path,
    origin: &str,
    definitions: &mut BTreeMap<String, SubagentDefinition>,
    origins: &mut BTreeMap<String, String>,
    tolerant: bool,
) -> Result<()> {
    let mut source_paths = BTreeMap::<String, PathBuf>::new();
    for path in list_definition_files(directory, "subagent directory")? {
        let Some(definition) = load_definition_file(&path, tolerant)? else {
            continue;
        };
        if let Some(previous_path) = source_paths.get(&definition.id) {
            if tolerant {
                log::warn!(
                    "vanora: ignoring duplicate subagent id {:?} in {}; already defined by {}",
                    definition.id,
                    path.display(),
                    previous_path.display()
                );
                continue;
            }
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

fn list_definition_files(directory: &Path, label: &str) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("read {label} {}", directory.display()));
        }
    };
    let mut paths = entries
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("list {label} {}", directory.display()))?;
    paths.retain(|path| path.is_file());
    paths.sort();
    Ok(paths)
}

fn load_definition_file(path: &Path, tolerant: bool) -> Result<Option<SubagentDefinition>> {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("toml") => match parse_definition(path) {
            Ok(definition) => Ok(Some(definition)),
            Err(error) if tolerant => {
                log::warn!(
                    "vanora: ignoring invalid subagent definition {}: {error:#}",
                    path.display()
                );
                Ok(None)
            }
            Err(error) => Err(error),
        },
        Some("md") => match parse_markdown_definition(path) {
            Ok(definition) => Ok(definition),
            // Markdown directories may also contain ordinary documentation.
            // A malformed or incomplete frontmatter block is not a role and
            // must not hide the rest of the catalog.
            Err(error) => {
                log::warn!(
                    "vanora: ignoring invalid subagent markdown {}: {error:#}",
                    path.display()
                );
                Ok(None)
            }
        },
        _ => Ok(None),
    }
}

/// Load definitions and track project provenance from the same filesystem read.
/// Build the authoritative role catalog used by settings pages and session RPC.
///
/// `parent_provider` and `parent_model` are `None` for a settings page that has
/// no live session. In that case a bare model selector has no resolved model
/// identity yet; the UI shows it as following the future parent session.
#[allow(clippy::too_many_arguments)]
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
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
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
    use crate::protocol::{SubagentRoleInfo, SubagentsCatalog};
    use sha2::{Digest, Sha256};

    // Project definitions are untrusted input until the workspace is trusted.
    // Do not read them into the catalog at all when trust is absent.
    let project_dir = if workspace_trusted {
        project_dir
    } else {
        Path::new("")
    };
    let (definitions, origins, _) =
        discover_agent_catalog_with_origins(user_dir, project_dir, scope, extra_paths)?;
    let parent = parent_model.unwrap_or("");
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
        let configured = models
            .roles
            .get(&id)
            .map(|entry| entry.model.trim().to_owned())
            .filter(|model| !model.is_empty() && !model.eq_ignore_ascii_case("inherit"));
        let selected = (!resolved.model.trim().is_empty()).then(|| resolved.model.clone());
        let (resolved_model, mut effective_source, mut fallback_reason) =
            if let Some((model, source, fallback)) =
                resolved_models.and_then(|models| models.get(&id))
            {
                (Some(model.clone()), source.clone(), fallback.clone())
            } else {
                let resolved_model = selected.as_deref().and_then(|selector| {
                    resolved_model_info(selector, parent_provider, parent_model)
                });
                (
                    resolved_model,
                    resolved.source.label().to_owned(),
                    (parent_model
                        .map(str::trim)
                        .filter(|model| !model.is_empty())
                        .is_none()
                        && resolved.model.trim().is_empty())
                    .then(|| "parent_unknown".to_owned()),
                )
            };
        // A same-provider qualified selector (`provider/model` where model is
        // the parent model) resolves to the parent model itself; the shared
        // identity helper can report that as a fallback because the provider
        // prefix was removed. Keep the catalog aligned with what dispatch does.
        if fallback_reason.is_some()
            && resolved.source != SubagentModelSource::Parent
            && let Some(model) = &resolved_model
            && selected.as_deref()
                == Some(format!("{}/{}", model.provider, model.model_id).as_str())
        {
            effective_source = resolved.source.label().to_owned();
            fallback_reason = None;
        }
        let (availability, reason) = if origin == "project" && !workspace_trusted {
            (
                "unavailable".to_owned(),
                Some("workspace_not_trusted".to_owned()),
            )
        } else if let Some(reason) = definition_unavailable_reason(&definition) {
            ("unavailable".to_owned(), Some(reason.to_owned()))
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
            selectable: true,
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
            isolation: definition.isolation.map(|isolation| match isolation {
                SubagentIsolation::Worktree => "worktree".to_owned(),
                SubagentIsolation::None => "none".to_owned(),
            }),
        });
    }
    let global_entry = models.model.as_ref().filter(|entry| {
        let model = entry.model.trim();
        !model.is_empty() && !model.eq_ignore_ascii_case("inherit")
    });
    let global_model = global_entry.map(|entry| entry.model.trim().to_owned());
    let global_source = global_entry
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

fn resolved_model_info(
    selector: &str,
    parent_provider: Option<&str>,
    parent_model: Option<&str>,
) -> Option<crate::protocol::ResolvedSubagentModelInfo> {
    use crate::protocol::ResolvedSubagentModelInfo;
    let selector = selector.trim();
    if selector.is_empty() {
        return None;
    }
    if let Some(parent_model) = parent_model
        .map(str::trim)
        .filter(|model| !model.is_empty())
        && selector == parent_model
    {
        return parent_provider.map(|provider| ResolvedSubagentModelInfo {
            provider: provider.to_owned(),
            model_id: selector.to_owned(),
        });
    }
    if let Some(parent_provider) = parent_provider {
        let known_parent_model =
            crate::runtime::model_catalog::find_model(parent_provider, selector).is_some()
                || super::model_selection::model_record_for_identity(parent_provider, selector)
                    .ok()
                    .flatten()
                    .is_some();
        if known_parent_model {
            return Some(ResolvedSubagentModelInfo {
                provider: parent_provider.to_owned(),
                model_id: selector.to_owned(),
            });
        }
    }
    if let Some((provider, model_id)) = selector.split_once('/')
        && !provider.is_empty()
        && !model_id.is_empty()
    {
        return Some(ResolvedSubagentModelInfo {
            provider: provider.to_owned(),
            model_id: model_id.to_owned(),
        });
    }
    parent_provider.map(|provider| ResolvedSubagentModelInfo {
        provider: provider.to_owned(),
        model_id: selector.to_owned(),
    })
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
#[allow(clippy::type_complexity)]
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
    let discovered = discover_catalog(user_dir, project_dir, scope, extra_paths, true)?;
    Ok((
        discovered.definitions,
        discovered.origins,
        discovered.project_ids,
    ))
}

pub(crate) fn discover_agent_catalog_with_extras(
    user_dir: &Path,
    project_dir: &Path,
    scope: AgentScope,
    extra_paths: &[PathBuf],
) -> Result<(BTreeMap<String, SubagentDefinition>, HashSet<String>)> {
    let discovered = discover_catalog(user_dir, project_dir, scope, extra_paths, true)?;
    Ok((discovered.definitions, discovered.project_ids))
}

fn parse_isolation(value: Option<&str>, path: &Path) -> Result<Option<SubagentIsolation>> {
    match value.map(str::trim) {
        None | Some("") => Ok(None),
        Some("none" | "direct") => Ok(Some(SubagentIsolation::None)),
        Some("worktree") => Ok(Some(SubagentIsolation::Worktree)),
        Some(other) => bail!(
            "invalid subagent isolation {other:?} in {}; expected `direct`, `none`, or `worktree`",
            path.display()
        ),
    }
}

/// Validate definition isolation settings. Both direct in-place execution
/// (`none` / `direct`) and `worktree` isolation are valid for any tool set;
/// callers explicitly choose `isolation` per task.
pub fn validate_definition_isolation(_definition: &SubagentDefinition) -> Result<()> {
    Ok(())
}

/// Validate the tool allowlist exactly as child dispatch will.
pub(crate) fn validate_definition_tools(definition: &SubagentDefinition) -> Result<()> {
    if definition.tools.is_empty() {
        return Ok(());
    }
    let allowed =
        crate::runtime::tools::normalize_tool_names(definition.tools.iter().cloned().collect());
    let disallowed = crate::runtime::tools::normalize_tool_names(
        definition.disallowed_tools.iter().cloned().collect(),
    );
    let allowed = allowed.difference(&disallowed).cloned().collect();
    crate::runtime::tools::definitions_for(Some(&allowed))?;
    Ok(())
}

/// Validate the definition checks that happen before a subagent can run.
pub(crate) fn validate_definition_for_dispatch(definition: &SubagentDefinition) -> Result<()> {
    validate_definition_isolation(definition)?;
    validate_definition_tools(definition)
}

/// Why a catalog role cannot be executed, if its definition fails dispatch checks.
pub(crate) fn definition_unavailable_reason(
    definition: &SubagentDefinition,
) -> Option<&'static str> {
    if validate_definition_isolation(definition).is_err() {
        Some("invalid_isolation")
    } else if validate_definition_tools(definition).is_err() {
        Some("invalid_tools")
    } else {
        None
    }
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
    available_subagents_prompt_with_origins(definitions, &BTreeMap::new())
}

/// Like [`available_subagents_prompt`], but includes objective invocation
/// qualifiers when a role comes from the project scope or declares a required
/// `isolation` mode. All roles remain flat peers in discovery order.
pub fn available_subagents_prompt_with_origins(
    definitions: &[SubagentDefinition],
    origins: &BTreeMap<String, String>,
) -> String {
    if definitions.is_empty() {
        return String::new();
    }
    let closing = "</available_subagents>";
    let mut output = String::from("<available_subagents>\n");
    let mut truncated = false;
    for definition in definitions {
        let description = one_line(&definition.description, 240);
        let mut tags = Vec::new();
        if origins
            .get(&definition.id)
            .is_some_and(|origin| origin == "project")
        {
            tags.push("project: agentScope=\"both\"");
        }
        match definition.isolation {
            Some(SubagentIsolation::None) => tags.push("isolation=\"direct\""),
            Some(SubagentIsolation::Worktree) => tags.push("isolation=\"worktree\""),
            None => {}
        }
        let qualifier = if tags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", tags.join(", "))
        };
        let line = format!("- {}: {}{}\n", definition.id, description, qualifier);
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
    fn definitions_have_no_default_isolation_and_allow_any_valid_toolset() -> Result<()> {
        let builtins = builtin_agents();
        for definition in &builtins {
            assert_eq!(
                definition.isolation, None,
                "built-in {:?} must have no default isolation",
                definition.id
            );
            validate_definition_isolation(definition)?;
        }

        let directory = tempfile::tempdir()?;
        let user = directory.path().join("user");
        fs::create_dir_all(&user)?;
        fs::write(
            user.join("omitted.toml"),
            "name = \"omitted\"\ndescription = \"omitted isolation\"\ntools = [\"write\", \"bash\"]\n",
        )?;
        fs::write(
            user.join("direct.toml"),
            "name = \"direct\"\ndescription = \"direct isolation\"\nisolation = \"direct\"\n",
        )?;
        fs::write(
            user.join("none.toml"),
            "name = \"none\"\ndescription = \"none isolation\"\nisolation = \"none\"\n",
        )?;
        fs::write(
            user.join("worktree.toml"),
            "name = \"worktree\"\ndescription = \"opt-in worktree\"\nisolation = \"worktree\"\n",
        )?;
        fs::write(
            user.join("markdown.md"),
            "---\nname: markdown\ndescription: markdown without isolation\n---\nHandle any task.\n",
        )?;

        let discovered =
            discover_agents(&user, directory.path().join("project"), AgentScope::User)?;
        let by_id = discovered
            .into_iter()
            .map(|definition| (definition.id.clone(), definition))
            .collect::<BTreeMap<_, _>>();
        for id in ["omitted", "markdown"] {
            assert_eq!(by_id[id].isolation, None, "{id}");
            validate_definition_isolation(&by_id[id])?;
        }
        for id in ["direct", "none"] {
            assert_eq!(by_id[id].isolation, Some(SubagentIsolation::None), "{id}");
            validate_definition_isolation(&by_id[id])?;
        }
        assert_eq!(
            by_id["worktree"].isolation,
            Some(SubagentIsolation::Worktree)
        );

        fs::write(
            user.join("bad-iso.toml"),
            "name = \"bad-iso\"\ndescription = \"bad\"\nisolation = \"sandbox\"\n",
        )?;
        assert!(
            discover_agents(&user, directory.path().join("project"), AgentScope::User).is_err()
        );
        Ok(())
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
        let general_agent = builtins
            .iter()
            .find(|definition| definition.id == "general")
            .expect("general");
        assert!(general_agent.tools.is_empty());
        assert!(general_agent.instructions.is_empty());
        assert!(builtins.iter().all(|definition| definition.id != "default"));

        let explorer = builtins
            .iter()
            .find(|definition| definition.id == "explorer")
            .expect("explorer");
        assert_eq!(explorer.isolation, None);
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

        let mut custom = builtins.clone();
        custom.push(SubagentDefinition {
            id: "release-packager".to_owned(),
            name: "release-packager".to_owned(),
            builtin: false,
            description: "Build and verify release installers.".to_owned(),
            tools: Vec::new(),
            model: None,
            isolation: Some(SubagentIsolation::None),
            disallowed_tools: Vec::new(),
            permission_mode: None,
            max_turns: None,
            effort: None,
            instructions: "Package and verify.".to_owned(),
        });
        let origins = BTreeMap::from([("release-packager".to_owned(), "project".to_owned())]);
        let with_origins = available_subagents_prompt_with_origins(&custom, &origins);
        assert!(
            with_origins.contains(
                "- release-packager: Build and verify release installers. [project: agentScope=\"both\", isolation=\"direct\"]"
            ),
            "{with_origins}"
        );
        assert!(
            with_origins.contains("- general: "),
            "built-in roles carry no constraint brackets: {with_origins}"
        );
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
                isolation: None,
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

    #[test]
    fn builtin_catalog_reports_planner_and_every_builtin_role() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let catalog = build_subagent_catalog(
            &directory.path().join("user"),
            &directory.path().join("project"),
            AgentScope::User,
            &[],
            &SubagentModels::default(),
            Some("anthropic"),
            Some("parent-model"),
            true,
        )?;
        let ids = catalog
            .roles
            .iter()
            .map(|role| role.id.as_str())
            .collect::<Vec<_>>();
        let mut expected = BUILTIN_AGENT_IDS.to_vec();
        expected.sort_unstable();
        assert_eq!(ids, expected);
        let planner = catalog
            .roles
            .iter()
            .find(|role| role.id == "planner")
            .expect("planner");
        assert_eq!(planner.origin, "builtin");
        assert_eq!(planner.name, "planner");
        assert_eq!(planner.availability, "available");
        assert_eq!(planner.reason, None);
        assert!(planner.selectable);
        assert!(planner.editable);
        assert_eq!(planner.permission_mode.as_deref(), Some("read-only"));
        assert_eq!(planner.isolation, None);
        assert_eq!(planner.source, "parent");
        assert_eq!(planner.effective_source, "parent");
        assert_eq_optional(&planner.fallback_reason, None);
        let general = catalog
            .roles
            .iter()
            .find(|role| role.id == "general")
            .expect("general");
        assert!(general.selectable);
        assert!(general.editable);
        assert_eq_optional(
            &general.resolved_model.as_ref().map(|m| m.model_id.as_str()),
            Some("parent-model"),
        );
        assert!(catalog.roles.iter().all(|role| role.id != "default"));
        Ok(())
    }

    fn assert_eq_optional<T: PartialEq + std::fmt::Debug>(actual: &Option<T>, expected: Option<T>) {
        assert_eq!(actual.as_ref(), expected.as_ref());
    }

    #[test]
    fn origin_matrix_overrides_builtin_plugin_user_project_and_uses_declared_name() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let user = directory.path().join("user");
        let project = directory.path().join("project");
        let plugin_dir = directory.path().join("plugin-dir");
        let plugin_file = directory.path().join("plugin-file.toml");
        fs::create_dir_all(&user)?;
        fs::create_dir_all(&project)?;
        fs::create_dir_all(&plugin_dir)?;
        fs::write(
            plugin_dir.join("plugin-worker-file.toml"),
            "name = \"worker\"\ndescription = \"plugin worker\"\ntools = [\"read\"]\n",
        )?;
        fs::write(
            plugin_dir.join("plugin-extra-file.toml"),
            "name = \"plugin-only\"\ndescription = \"plugin only\"\ntools = [\"read\"]\n",
        )?;
        fs::write(
            &plugin_file,
            "name = \"plugin-file-role\"\ndescription = \"plugin file role\"\ntools = [\"read\"]\n",
        )?;
        fs::write(
            user.join("user-worker-file.toml"),
            "name = \"worker\"\ndescription = \"user worker\"\ntools = [\"read\"]\n",
        )?;
        fs::write(
            user.join("docs-file.md"),
            "---\nname: md-role\ndescription: Markdown role\ntools: [read]\nisolation: none\n---\nRead only.\n",
        )?;
        fs::write(
            project.join("project-worker-file.toml"),
            "name = \"worker\"\ndescription = \"project worker\"\ntools = [\"read\"]\n",
        )?;
        fs::write(
            project.join("project-only-file.toml"),
            "name = \"project-only\"\ndescription = \"project only\"\ntools = [\"read\"]\n",
        )?;
        let extras = vec![plugin_dir.clone(), plugin_file.clone()];

        let (user_defs, user_origins, _) =
            discover_agent_catalog_with_origins(&user, &project, AgentScope::User, &extras)?;
        assert_eq!(user_origins["worker"], "user");
        assert_eq!(user_defs["worker"].description, "user worker");
        assert_eq!(user_origins["plugin-only"], "plugin");
        assert_eq!(user_defs["plugin-only"].description, "plugin only");
        assert_eq!(user_origins["plugin-file-role"], "plugin");
        assert_eq!(user_origins["md-role"], "user");
        assert!(!user_defs.contains_key("docs-file"));
        assert!(!user_defs.contains_key("user-worker-file"));
        assert_eq!(user_origins["explorer"], "builtin");
        assert!(!user_defs.contains_key("project-only"));

        let (project_defs, project_origins, project_ids) =
            discover_agent_catalog_with_origins(&user, &project, AgentScope::Project, &extras)?;
        assert_eq!(project_origins["worker"], "project");
        assert_eq!(project_defs["worker"].description, "project worker");
        assert_eq!(project_origins["project-only"], "project");
        assert!(project_ids.contains("worker") && project_ids.contains("project-only"));
        assert!(!project_defs.contains_key("md-role"));
        assert!(!project_defs.contains_key("plugin-only"));

        let (both_defs, both_origins, both_project_ids) =
            discover_agent_catalog_with_origins(&user, &project, AgentScope::Both, &extras)?;
        assert_eq!(both_origins["worker"], "project");
        assert_eq!(both_defs["worker"].description, "project worker");
        assert_eq!(both_origins["md-role"], "user");
        assert_eq!(both_origins["plugin-only"], "plugin");
        assert_eq!(both_origins["plugin-file-role"], "plugin");
        assert_eq!(both_origins["explorer"], "builtin");
        assert!(both_project_ids.contains("worker"));
        assert!(!both_project_ids.contains("md-role"));
        assert!(!both_defs.contains_key("user-worker-file"));
        assert!(!both_defs.contains_key("plugin-worker-file"));
        assert!(!both_defs.contains_key("project-worker-file"));

        let via_extras = discover_agents_with_extras(&user, &project, AgentScope::Both, &extras)?;
        let worker = via_extras
            .iter()
            .find(|definition| definition.id == "worker")
            .expect("worker");
        assert_eq!(worker.description, "project worker");
        assert!(!worker.builtin);
        Ok(())
    }

    #[test]
    fn catalog_tolerates_invalid_markdown_and_plain_json_and_ignores_model_only_roles() -> Result<()>
    {
        let directory = tempfile::tempdir()?;
        let user = directory.path().join("user");
        let project = directory.path().join("project");
        fs::create_dir_all(&user)?;
        fs::write(
            user.join("good.toml"),
            "name = \"good\"\ndescription = \"good role\"\ntools = [\"read\"]\nisolation = \"none\"\n",
        )?;
        fs::write(
            user.join("broken.md"),
            "---\nname: [unterminated\ndescription: broken\n---\nbody\n",
        )?;
        fs::write(
            user.join("incomplete.md"),
            "---\nname: incomplete\n---\nmissing description\n",
        )?;
        fs::write(user.join("plain.md"), "# Ordinary documentation\n")?;
        fs::write(
            user.join("plain.json"),
            r#"{"name":"json-role","description":"should not be a role"}"#,
        )?;
        fs::write(
            user.join("broken.toml"),
            "name = \"broken\"\ndescription = \"x\"\nunknown_field = true\n",
        )?;
        let models = SubagentModels {
            model: None,
            roles: BTreeMap::from([(
                "ghost".to_owned(),
                SubagentRoleModel {
                    model: "ghost-model".to_owned(),
                    source: SubagentModelSource::User,
                },
            )]),
        };
        let catalog = build_subagent_catalog(
            &user,
            &project,
            AgentScope::User,
            &[],
            &models,
            Some("anthropic"),
            Some("parent-model"),
            true,
        )?;
        let ids = catalog
            .roles
            .iter()
            .map(|role| role.id.as_str())
            .collect::<Vec<_>>();
        assert!(ids.contains(&"good"));
        assert!(ids.contains(&"planner"));
        for absent in ["broken", "incomplete", "json-role", "ghost", "plain"] {
            assert!(
                !ids.contains(&absent),
                "{absent} must not be a role: {ids:?}"
            );
        }
        let good = catalog
            .roles
            .iter()
            .find(|role| role.id == "good")
            .expect("good");
        assert_eq!(good.origin, "user");
        assert_eq!(good.availability, "available");

        // A malformed Markdown file is skipped even by the strict public API.
        fs::remove_file(user.join("broken.toml"))?;
        let discovered = discover_agents(&user, &project, AgentScope::User)?;
        let ids = discovered
            .iter()
            .map(|definition| definition.id.as_str())
            .collect::<Vec<_>>();
        assert!(ids.contains(&"good"));
        assert!(ids.contains(&"planner"));
        assert!(!ids.contains(&"broken"));
        assert!(!ids.contains(&"incomplete"));
        assert!(!ids.contains(&"json-role"));
        assert!(!ids.contains(&"ghost"));
        Ok(())
    }

    #[test]
    fn catalog_enforces_workspace_trust_and_reports_project_confirmation() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let user = directory.path().join("user");
        let project = directory.path().join("project");
        write_agent(&user, "custom", "user custom")?;
        write_agent(&user, "user-only", "user only")?;
        write_agent(&project, "worker", "project worker")?;
        write_agent(&project, "project-only", "project only")?;

        let untrusted = build_subagent_catalog(
            &user,
            &project,
            AgentScope::Both,
            &[],
            &SubagentModels::default(),
            Some("anthropic"),
            Some("parent-model"),
            false,
        )?;
        assert!(!untrusted.workspace_trusted);
        let ids = untrusted
            .roles
            .iter()
            .map(|role| role.id.as_str())
            .collect::<Vec<_>>();
        assert!(
            !ids.contains(&"project-only"),
            "untrusted project role loaded: {ids:?}"
        );
        let custom = untrusted
            .roles
            .iter()
            .find(|role| role.id == "custom")
            .expect("custom");
        assert_eq!(custom.origin, "user");
        let worker = untrusted
            .roles
            .iter()
            .find(|role| role.id == "worker")
            .expect("builtin worker");
        assert_eq!(worker.origin, "builtin");
        assert_eq!(worker.availability, "available");

        let trusted = build_subagent_catalog(
            &user,
            &project,
            AgentScope::Both,
            &[],
            &SubagentModels::default(),
            Some("anthropic"),
            Some("parent-model"),
            true,
        )?;
        assert!(trusted.workspace_trusted);
        let worker = trusted
            .roles
            .iter()
            .find(|role| role.id == "worker")
            .expect("project worker");
        assert_eq!(worker.origin, "project");
        assert_eq!(worker.availability, "needs_confirmation");
        assert_eq!(worker.reason.as_deref(), Some("project_role_confirmation"));
        assert!(!worker.editable);
        assert!(worker.selectable);
        let project_only = trusted
            .roles
            .iter()
            .find(|role| role.id == "project-only")
            .expect("project only");
        assert_eq!(project_only.origin, "project");
        assert_eq!(project_only.availability, "needs_confirmation");
        assert!(trusted.roles.iter().any(|role| role.id == "user-only"));
        Ok(())
    }

    #[test]
    fn catalog_marks_invalid_tool_limits_unavailable_and_allows_direct_writers() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let user = directory.path().join("user");
        fs::create_dir_all(&user)?;
        fs::write(
            user.join("direct-writer.toml"),
            "name = \"direct-writer\"\ndescription = \"direct writer\"\ntools = [\"write\"]\nisolation = \"none\"\n",
        )?;
        fs::write(
            user.join("bad-tool.toml"),
            "name = \"bad-tool\"\ndescription = \"parent tool\"\ntools = [\"agent\"]\n",
        )?;
        fs::write(
            user.join("bad-unknown.toml"),
            "name = \"bad-unknown\"\ndescription = \"unknown tool\"\ntools = [\"does_not_exist\"]\n",
        )?;
        let catalog = build_subagent_catalog(
            &user,
            &directory.path().join("project"),
            AgentScope::User,
            &[],
            &SubagentModels::default(),
            Some("anthropic"),
            Some("parent-model"),
            true,
        )?;
        let role = |id: &str| {
            catalog
                .roles
                .iter()
                .find(|role| role.id == id)
                .unwrap_or_else(|| panic!("missing role {id}"))
        };
        assert_eq!(role("direct-writer").availability, "available");
        assert_eq!(role("direct-writer").reason, None);
        assert_eq!(role("bad-tool").availability, "unavailable");
        assert_eq!(role("bad-tool").reason.as_deref(), Some("invalid_tools"));
        assert_eq!(role("bad-unknown").availability, "unavailable");
        assert_eq!(role("bad-unknown").reason.as_deref(), Some("invalid_tools"));
        assert_eq!(role("planner").availability, "available");
        Ok(())
    }

    #[test]
    fn model_resolution_covers_inherit_clearing_and_layer_precedence() {
        let mut models = SubagentModels {
            model: Some(SubagentRoleModel {
                model: "global/model".to_owned(),
                source: SubagentModelSource::User,
            }),
            roles: BTreeMap::from([
                (
                    "worker".to_owned(),
                    SubagentRoleModel {
                        model: "project/worker".to_owned(),
                        source: SubagentModelSource::Project,
                    },
                ),
                (
                    "general".to_owned(),
                    SubagentRoleModel {
                        model: "user/general".to_owned(),
                        source: SubagentModelSource::User,
                    },
                ),
                (
                    "inherit-role".to_owned(),
                    SubagentRoleModel {
                        model: "inherit".to_owned(),
                        source: SubagentModelSource::User,
                    },
                ),
            ]),
        };
        assert_eq!(
            models.resolve("worker", Some("definition/model"), "parent/model"),
            ResolvedSubagentModel {
                model: "definition/model".to_owned(),
                source: SubagentModelSource::Definition,
            }
        );
        assert_eq!(
            models.resolve("worker", Some("inherit"), "parent/model"),
            ResolvedSubagentModel {
                model: "parent/model".to_owned(),
                source: SubagentModelSource::Parent,
            }
        );
        assert_eq!(
            models.resolve("worker", None, "parent/model"),
            ResolvedSubagentModel {
                model: "project/worker".to_owned(),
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
            models.resolve("inherit-role", None, "parent/model"),
            ResolvedSubagentModel {
                model: "parent/model".to_owned(),
                source: SubagentModelSource::Parent,
            }
        );
        assert_eq!(
            models.resolve("general", None, "parent/model"),
            ResolvedSubagentModel {
                model: "user/general".to_owned(),
                source: SubagentModelSource::User,
            }
        );
        // A user edit cannot replace a project override, and clearing the user
        // setting removes only the user layer.
        models.set_user_role_model("worker", Some("user/worker"));
        assert_eq!(
            models.resolve("worker", None, "parent/model").source,
            SubagentModelSource::Project
        );
        models.set_user_role_model("worker", None);
        assert_eq!(
            models.resolve("worker", None, "parent/model").model,
            "project/worker"
        );
        models.set_user_role_model("reviewer", Some("  user/reviewer  "));
        assert_eq!(
            models.resolve("reviewer", None, "parent/model"),
            ResolvedSubagentModel {
                model: "user/reviewer".to_owned(),
                source: SubagentModelSource::User,
            }
        );
        models.set_user_role_model("reviewer", Some("   "));
        assert_eq!(
            models.resolve("reviewer", None, "parent/model"),
            ResolvedSubagentModel {
                model: "global/model".to_owned(),
                source: SubagentModelSource::User,
            }
        );
        models.set_user_role_model("reviewer", None);
        assert_eq!(
            models.resolve("reviewer", None, "parent/model"),
            ResolvedSubagentModel {
                model: "global/model".to_owned(),
                source: SubagentModelSource::User,
            }
        );
        models.model = Some(SubagentRoleModel {
            model: "inherit".to_owned(),
            source: SubagentModelSource::User,
        });
        assert_eq!(
            models.resolve("reviewer", None, "parent/model"),
            ResolvedSubagentModel {
                model: "parent/model".to_owned(),
                source: SubagentModelSource::Parent,
            }
        );
    }

    #[test]
    fn catalog_static_resolution_handles_slash_ids_and_same_provider_qualified_parent() -> Result<()>
    {
        let directory = tempfile::tempdir()?;
        let user = directory.path().join("user");
        let project = directory.path().join("project");
        let models = SubagentModels {
            model: None,
            roles: BTreeMap::from([
                (
                    "worker".to_owned(),
                    SubagentRoleModel {
                        model: "openai/gpt-4.1-mini".to_owned(),
                        source: SubagentModelSource::User,
                    },
                ),
                (
                    "reviewer".to_owned(),
                    SubagentRoleModel {
                        model: "anthropic/claude-sonnet".to_owned(),
                        source: SubagentModelSource::User,
                    },
                ),
            ]),
        };
        let catalog = build_subagent_catalog(
            &user,
            &project,
            AgentScope::User,
            &[],
            &models,
            Some("anthropic"),
            Some("claude-sonnet"),
            true,
        )?;
        let worker = catalog
            .roles
            .iter()
            .find(|role| role.id == "worker")
            .unwrap();
        let resolved = worker
            .resolved_model
            .as_ref()
            .expect("cross-provider identity");
        assert_eq!(resolved.provider, "openai");
        assert_eq!(resolved.model_id, "gpt-4.1-mini");
        assert_eq!(worker.effective_source, "user");
        assert_eq!(worker.fallback_reason, None);

        // A parent model with a slash keeps the parent provider instead of
        // splitting the model ID into a different provider.
        let models = SubagentModels {
            model: None,
            roles: BTreeMap::from([(
                "worker".to_owned(),
                SubagentRoleModel {
                    model: "anthropic/claude-3.5-sonnet".to_owned(),
                    source: SubagentModelSource::User,
                },
            )]),
        };
        let catalog = build_subagent_catalog(
            &user,
            &project,
            AgentScope::User,
            &[],
            &models,
            Some("openrouter"),
            Some("anthropic/claude-3.5-sonnet"),
            true,
        )?;
        let worker = catalog
            .roles
            .iter()
            .find(|role| role.id == "worker")
            .unwrap();
        let resolved = worker
            .resolved_model
            .as_ref()
            .expect("parent slash identity");
        assert_eq!(resolved.provider, "openrouter");
        assert_eq!(resolved.model_id, "anthropic/claude-3.5-sonnet");

        // Without a live parent provider a bare selector has no invented identity.
        let bare = SubagentModels {
            model: None,
            roles: BTreeMap::from([(
                "worker".to_owned(),
                SubagentRoleModel {
                    model: "bare-model".to_owned(),
                    source: SubagentModelSource::User,
                },
            )]),
        };
        let catalog = build_subagent_catalog(
            &user,
            &project,
            AgentScope::User,
            &[],
            &bare,
            None,
            None,
            true,
        )?;
        let worker = catalog
            .roles
            .iter()
            .find(|role| role.id == "worker")
            .unwrap();
        assert!(worker.resolved_model.is_none());
        assert_eq!(worker.selected_model.as_deref(), Some("bare-model"));
        Ok(())
    }

    #[test]
    fn catalog_corrects_same_provider_qualified_parent_fallback_reporting() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let user = directory.path().join("user");
        let project = directory.path().join("project");
        let models = SubagentModels {
            model: None,
            roles: BTreeMap::from([(
                "worker".to_owned(),
                SubagentRoleModel {
                    model: "anthropic/claude-sonnet".to_owned(),
                    source: SubagentModelSource::User,
                },
            )]),
        };
        let resolved = BTreeMap::from([(
            "worker".to_owned(),
            (
                crate::protocol::ResolvedSubagentModelInfo {
                    provider: "anthropic".to_owned(),
                    model_id: "claude-sonnet".to_owned(),
                },
                "parent".to_owned(),
                Some("model_unavailable".to_owned()),
            ),
        )]);
        let catalog = build_subagent_catalog_with_resolved(
            &user,
            &project,
            AgentScope::User,
            &[],
            &models,
            Some("anthropic"),
            Some("claude-sonnet"),
            true,
            Some(&resolved),
        )?;
        let worker = catalog
            .roles
            .iter()
            .find(|role| role.id == "worker")
            .unwrap();
        assert_eq!(worker.effective_source, "user");
        assert_eq!(worker.fallback_reason, None);
        Ok(())
    }
}
