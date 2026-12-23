//! Discovery and reloading of session workspace resources.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};

use crate::runtime::{
    AgentSession, McpConfig, PromptTemplates, RunConfig, SkillCatalog, VanoraSettings,
    plugins::{PluginLoadConfig, PluginManager, load_plugins},
    workspace_trust::WorkspaceTrustStore,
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
    /// `--trust-project`: trust project plugins in every workspace this
    /// process opens, without recording their hashes.
    pub trust_project: bool,
    /// The plugins of the running Core itself, whose scheduler and chat
    /// bindings the plugins of each session share.
    pub host_plugins: Option<Arc<PluginManager>>,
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
            trust_project: false,
            host_plugins: None,
        }
    }

    /// Whether project plugins load without a recorded hash: the process was
    /// started with `--trust-project`, or the user always trusts them.
    pub fn trusts_project_plugins(&self, settings: &VanoraSettings) -> bool {
        self.trust_project || settings.trust_project_plugins
    }

    /// Load resources for a workspace whose project trust must be evaluated independently.
    pub async fn load(&self, workspace: &Path) -> Result<WorkspaceSessionResources> {
        let decision = WorkspaceTrustStore::new(&self.user_config_dir).status(workspace)?;
        self.load_with_trust(&decision.workspace, decision.allows_project_resources())
            .await
    }

    /// Load resources with an explicit decision for this session or task.
    pub async fn load_with_trust(
        &self,
        workspace: &Path,
        trusted: bool,
    ) -> Result<WorkspaceSessionResources> {
        self.load_with_process_resources(workspace, trusted, true)
            .await
    }

    /// Load the task's configuration and instructions. Plugin runtimes and MCP
    /// servers execute outside shell confinement, so tasks cannot start them.
    pub async fn load_for_host_task(
        &self,
        workspace: &Path,
        trusted: bool,
    ) -> Result<WorkspaceSessionResources> {
        self.load_with_process_resources(workspace, trusted, false)
            .await
    }

    async fn load_with_process_resources(
        &self,
        workspace: &Path,
        trusted: bool,
        load_process_resources: bool,
    ) -> Result<WorkspaceSessionResources> {
        let settings = Arc::new(if trusted {
            VanoraSettings::read_for_workspace(workspace, &self.user_config_dir)
        } else {
            VanoraSettings::read_for_user(&self.user_config_dir)
        });
        let mut plugins = match &self.host_plugins {
            Some(host) if load_process_resources => host.for_session(),
            _ => PluginManager::empty(),
        };
        if load_process_resources && let Some(cli_plugins) = &self.cli_plugins {
            let config = PluginLoadConfig {
                workspace,
                user_config_dir: &self.user_config_dir,
                settings: &settings,
                cli_plugins,
                workspace_trusted: trusted,
                trust_project: self.trusts_project_plugins(&settings),
            };
            for error in load_plugins(&mut plugins, &config).await {
                log::warn!("vanora: plugin: {error}");
            }
        }

        let mut mcp = if !load_process_resources {
            McpConfig::default()
        } else if trusted {
            McpConfig::load_for_project(workspace)?
        } else {
            McpConfig::load_default()?
        };
        for (plugin, path) in plugins.mcp_paths() {
            match McpConfig::load_from_path(&path) {
                Ok(plugin_mcp) => mcp.servers.extend(
                    plugin_mcp
                        .servers
                        .into_iter()
                        .map(|(name, server)| (format!("{plugin}__{name}"), server)),
                ),
                Err(error) => log::warn!("vanora: plugin {plugin} MCP config: {error:#}"),
            }
        }

        let catalogs = self
            .discover_catalogs(workspace, trusted, Some(&settings), &plugins)
            .await?;

        Ok(WorkspaceSessionResources {
            trusted,
            settings,
            mcp,
            prompt_templates: catalogs.prompt_templates,
            skills: catalogs.skills,
            prompt_paths: catalogs.prompt_paths,
            skill_paths: catalogs.skill_paths,
            plugins: Arc::new(plugins),
        })
    }

    async fn discover_catalogs(
        &self,
        workspace: &Path,
        trusted: bool,
        settings: Option<&VanoraSettings>,
        plugins: &PluginManager,
    ) -> Result<WorkspaceCatalogs> {
        let mut prompt_paths = self.extra_prompt_paths.clone();
        let mut skill_paths = self.extra_skill_paths.clone();
        if let Some(settings) = settings {
            prompt_paths.extend(settings.prompt_paths());
            skill_paths.extend(settings.skill_paths());
        }
        prompt_paths.extend(plugins.prompt_paths().into_iter().map(|(_, path)| path));
        skill_paths.extend(plugins.skill_roots().into_iter().map(|(_, path)| path));

        let workspace = workspace.to_path_buf();
        let user_config_dir = self.user_config_dir.clone();
        let default_prompts = self.default_prompts;
        let default_skills = self.default_skills;
        tokio::task::spawn_blocking(move || {
            let (prompt_templates, skills) = discover_workspace_catalogs_with_trust(
                trusted.then_some(workspace.as_path()),
                Some(&user_config_dir),
                default_prompts,
                default_skills,
                &prompt_paths,
                &skill_paths,
            );
            WorkspaceCatalogs {
                prompt_templates,
                skills,
                prompt_paths,
                skill_paths,
            }
        })
        .await
        .context("discover workspace catalogs")
    }
}

struct WorkspaceCatalogs {
    prompt_templates: Arc<PromptTemplates>,
    skills: Arc<SkillCatalog>,
    prompt_paths: Vec<PathBuf>,
    skill_paths: Vec<PathBuf>,
}

impl AgentSession {
    /// Capture the discovery settings of the frontend that opened this session.
    pub fn set_workspace_resource_options(&mut self, options: WorkspaceResourceOptions) {
        self.workspace_resource_options = Some(options);
    }

    /// Discover current files in the session's own workspace, retaining the
    /// captured settings and installed plugin registrations.
    pub async fn reload_workspace_resources(&mut self) -> Result<bool> {
        self.ensure_workspace_reload_idle()?;
        let options = self
            .workspace_resource_options
            .as_ref()
            .context("workspace resource discovery is unavailable for this session")?;
        let settings = if self.workspace_trusted {
            VanoraSettings::read_for_workspace(&self.tool_dir, &options.user_config_dir)
        } else {
            VanoraSettings::read_for_user(&options.user_config_dir)
        };
        // Plugins enabled, disabled, added or removed since the session opened
        // (with `/plugins`, say) join it too, with their commands, prompts and
        // skills, as they joined a terminal's own session. A session that may
        // not start plugin runtimes (a Host task) has none to reload.
        if let Some(cli_plugins) = &options.cli_plugins {
            let config = PluginLoadConfig {
                workspace: &self.tool_dir,
                user_config_dir: &options.user_config_dir,
                settings: &settings,
                cli_plugins,
                workspace_trusted: self.workspace_trusted,
                trust_project: options.trusts_project_plugins(&settings),
            };
            for error in self.plugins().reload_from_config(&config).await {
                log::warn!("vanora: plugin: {error}");
            }
        }
        let catalogs = options
            .discover_catalogs(
                &self.tool_dir,
                self.workspace_trusted,
                Some(&settings),
                self.plugins(),
            )
            .await?;
        self.set_settings(Arc::new(settings));
        self.reload_prompt_resources(catalogs.prompt_templates, catalogs.skills)
    }

    /// Register one owner-supplied local plugin directory with this live
    /// session and reload the workspace plugin catalog while idle.
    pub async fn register_local_plugin(&mut self, plugin_path: PathBuf) -> Result<()> {
        let options = self
            .workspace_resource_options
            .as_mut()
            .context("workspace resource discovery is unavailable for this session")?;
        let cli_plugins = options.cli_plugins.get_or_insert_with(Vec::new);
        if !cli_plugins.iter().any(|path| path == &plugin_path) {
            cli_plugins.push(plugin_path);
        }
        self.reload_workspace_resources().await?;
        Ok(())
    }

    /// Revoke a previously registered local plugin directory and reload the
    /// workspace plugin catalog while idle.
    pub async fn unregister_local_plugin(&mut self, plugin_path: &Path) -> Result<()> {
        let options = self
            .workspace_resource_options
            .as_mut()
            .context("workspace resource discovery is unavailable for this session")?;
        if let Some(cli_plugins) = options.cli_plugins.as_mut() {
            cli_plugins.retain(|path| path != plugin_path);
        }
        self.reload_workspace_resources().await?;
        Ok(())
    }

    /// Replace the prompt catalogs and refresh the system prompt as one idle
    /// worker operation. Returns whether contextual instructions changed.
    pub fn reload_prompt_resources(
        &mut self,
        prompt_templates: Arc<PromptTemplates>,
        skills: Arc<SkillCatalog>,
    ) -> Result<bool> {
        self.ensure_workspace_reload_idle()?;
        let context_changed = self.reload_context_files()?;
        self.set_prompt_templates(prompt_templates);
        self.set_skill_catalog(skills);
        Ok(context_changed)
    }

    fn ensure_workspace_reload_idle(&self) -> Result<()> {
        let queue = self.queue.status();
        ensure!(
            !queue.running
                && queue.steering_count == 0
                && queue.follow_up_count == 0
                && *self.bash_control.active_count.borrow() == 0
                && !self
                    .compaction_active
                    .load(std::sync::atomic::Ordering::Acquire),
            "workspace resource reload requires an idle session"
        );
        Ok(())
    }
}

/// The loaded resources for one workspace.
pub struct WorkspaceSessionResources {
    pub trusted: bool,
    pub settings: Arc<VanoraSettings>,
    pub mcp: McpConfig,
    pub prompt_templates: Arc<PromptTemplates>,
    pub skills: Arc<SkillCatalog>,
    pub prompt_paths: Vec<PathBuf>,
    pub skill_paths: Vec<PathBuf>,
    plugins: Arc<PluginManager>,
}

impl WorkspaceSessionResources {
    pub fn plugins(&self) -> &Arc<PluginManager> {
        &self.plugins
    }

    /// Set trust-sensitive construction inputs before starting or restoring a session.
    pub fn configure(&self, config: &mut RunConfig) {
        config.workspace_trusted = self.trusted;
        config.mcp = self.mcp.clone();
    }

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
    discover_workspace_catalogs_with_trust(
        Some(workspace),
        user_config_dir,
        default_prompts,
        default_skills,
        prompt_paths,
        skill_paths,
    )
}

/// Discover project defaults iff a trusted workspace was provided.
pub fn discover_workspace_catalogs_with_trust(
    workspace: Option<&Path>,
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
            workspace.filter(|_| default_prompts),
            user_prompt_dir.as_deref(),
            prompt_paths,
        )),
        Arc::new(SkillCatalog::discover(
            workspace.filter(|_| default_skills),
            &user_skill_dirs,
            skill_paths,
        )),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn workspace_gate_precedes_settings_and_prompt_discovery() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let user = directory.path().join("user");
        let workspace = directory.path().join("workspace");
        std::fs::create_dir_all(user.join("prompts"))?;
        std::fs::create_dir_all(workspace.join(".vanora/prompts"))?;
        std::fs::write(
            user.join("settings.json"),
            r#"{"defaultModel":"user-test"}"#,
        )?;
        std::fs::write(
            workspace.join(".vanora/settings.json"),
            r#"{"defaultModel":"project-test"}"#,
        )?;
        std::fs::write(user.join("prompts/help-user.md"), "user prompt")?;
        std::fs::write(
            workspace.join(".vanora/prompts/help-project.md"),
            "project prompt",
        )?;
        let mut resources = WorkspaceResourceOptions::new(user.clone());
        resources.cli_plugins = None;

        let unreviewed = resources.load(&workspace).await?;
        assert!(!unreviewed.trusted);
        assert_eq!(
            unreviewed.settings.default_model.as_deref(),
            Some("user-test")
        );
        assert_eq!(unreviewed.prompt_templates.commands().count(), 1);

        let trust_store = WorkspaceTrustStore::new(user);
        trust_store.set(&workspace, true)?;
        let trusted = resources.load(&workspace).await?;
        assert!(trusted.trusted);
        assert_eq!(
            trusted.settings.default_model.as_deref(),
            Some("project-test")
        );
        assert_eq!(trusted.prompt_templates.commands().count(), 2);

        let restricted = resources.load_with_trust(&workspace, false).await?;
        assert!(!restricted.trusted);
        assert_eq!(restricted.prompt_templates.commands().count(), 1);
        assert!(trust_store.status(&workspace)?.allows_project_resources());
        let task = resources.load_for_host_task(&workspace, true).await?;
        assert!(task.trusted);
        assert!(task.mcp.servers.is_empty());
        assert_eq!(task.prompt_templates.commands().count(), 2);
        Ok(())
    }
}
