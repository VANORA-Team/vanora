//! Workspace resources used when a session opens outside the startup workspace.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Result;

use crate::{
    AgentSession, McpConfig, PromptTemplates, SkillCatalog, VanoraSettings,
    plugins::{PluginLoadConfig, PluginManager, load_plugins},
};

/// Resource discovery settings shared by the local frontend and the server.
#[derive(Clone)]
pub struct WorkspaceResourceOptions {
    pub user_config_dir: PathBuf,
    pub cli_plugins: Option<Vec<PathBuf>>,
    pub default_prompts: bool,
    pub default_skills: bool,
    pub extra_prompt_paths: Vec<PathBuf>,
    pub extra_skill_paths: Vec<PathBuf>,
}

impl WorkspaceResourceOptions {
    pub fn new(user_config_dir: PathBuf) -> Self {
        Self {
            user_config_dir,
            cli_plugins: Some(Vec::new()),
            default_prompts: true,
            default_skills: true,
            extra_prompt_paths: Vec::new(),
            extra_skill_paths: Vec::new(),
        }
    }

    /// Load resources for a workspace whose project trust must be evaluated independently.
    pub async fn load(&self, workspace: &Path) -> Result<WorkspaceSessionResources> {
        let settings = Arc::new(VanoraSettings::read_for_workspace(
            workspace,
            &self.user_config_dir,
        ));
        let mut plugins = PluginManager::empty();
        if let Some(cli_plugins) = &self.cli_plugins {
            let config = PluginLoadConfig {
                workspace,
                user_config_dir: &self.user_config_dir,
                settings: &settings,
                cli_plugins,
                trust_project: false,
            };
            for error in load_plugins(&mut plugins, &config).await {
                eprintln!("vanora: plugin: {error}");
            }
        }

        let mut mcp = McpConfig::load_for_project(workspace)?;
        for (plugin, path) in plugins.mcp_paths() {
            match McpConfig::load_from_path(&path) {
                Ok(plugin_mcp) => mcp.servers.extend(
                    plugin_mcp
                        .servers
                        .into_iter()
                        .map(|(name, server)| (format!("{plugin}__{name}"), server)),
                ),
                Err(error) => eprintln!("vanora: plugin {plugin} MCP config: {error:#}"),
            }
        }

        let mut prompt_paths = self.extra_prompt_paths.clone();
        prompt_paths.extend(settings.prompt_paths());
        prompt_paths.extend(plugins.prompt_paths().into_iter().map(|(_, path)| path));
        let mut skill_paths = self.extra_skill_paths.clone();
        skill_paths.extend(settings.skill_paths());
        skill_paths.extend(plugins.skill_roots().into_iter().map(|(_, path)| path));

        let workspace = workspace.to_path_buf();
        let user_config_dir = self.user_config_dir.clone();
        let default_prompts = self.default_prompts;
        let default_skills = self.default_skills;
        let (prompt_templates, skills, prompt_paths, skill_paths) =
            tokio::task::spawn_blocking(move || {
                let (prompt_templates, skills) = discover_workspace_catalogs(
                    &workspace,
                    Some(&user_config_dir),
                    default_prompts,
                    default_skills,
                    &prompt_paths,
                    &skill_paths,
                );
                (prompt_templates, skills, prompt_paths, skill_paths)
            })
            .await?;

        Ok(WorkspaceSessionResources {
            settings,
            mcp,
            prompt_templates,
            skills,
            prompt_paths,
            skill_paths,
            plugins: Arc::new(plugins),
        })
    }
}

/// The loaded resources for one workspace.
pub struct WorkspaceSessionResources {
    pub settings: Arc<VanoraSettings>,
    pub mcp: McpConfig,
    pub prompt_templates: Arc<PromptTemplates>,
    pub skills: Arc<SkillCatalog>,
    pub prompt_paths: Vec<PathBuf>,
    pub skill_paths: Vec<PathBuf>,
    plugins: Arc<PluginManager>,
}

impl WorkspaceSessionResources {
    /// Install the resources that are set after construction. Use `mcp` in the run config.
    pub fn install(&self, session: &mut AgentSession) {
        session.set_settings(Arc::clone(&self.settings));
        session.set_prompt_templates(Arc::clone(&self.prompt_templates));
        session.set_skill_catalog(Arc::clone(&self.skills));
        session.set_plugins(Arc::clone(&self.plugins));
    }
}

/// Discover catalog defaults and explicitly supplied paths for a workspace.
pub fn discover_workspace_catalogs(
    workspace: &Path,
    user_config_dir: Option<&Path>,
    default_prompts: bool,
    default_skills: bool,
    prompt_paths: &[PathBuf],
    skill_paths: &[PathBuf],
) -> (Arc<PromptTemplates>, Arc<SkillCatalog>) {
    let user_prompt_dir = user_config_dir
        .filter(|_| default_prompts)
        .map(|dir| dir.join("prompts"));
    let mut user_skill_dirs = Vec::new();
    if let Some(dir) = user_config_dir.filter(|_| default_skills) {
        user_skill_dirs.push(dir.join("skills"));
        if let Some(parent) = dir.parent() {
            user_skill_dirs.push(parent.join(".agents/skills"));
        }
    }
    (
        Arc::new(PromptTemplates::discover(
            default_prompts.then_some(workspace),
            user_prompt_dir.as_deref(),
            prompt_paths,
        )),
        Arc::new(SkillCatalog::discover(
            default_skills.then_some(workspace),
            &user_skill_dirs,
            skill_paths,
        )),
    )
}
