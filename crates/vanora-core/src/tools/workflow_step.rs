//! Workspace selection and permission checks for one awaited workflow step.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::{
    ChildPermission, SubagentLocation, ToolCall, authorize, child_session_permissions,
    definition_permission_mode, permission_mode_for, run_child_agent,
};
use crate::{
    AgentQueueHandle, CancellationToken, PermissionMode, SandboxMode, SubagentConfig,
    SubagentDefinition, SubagentIsolation,
    interaction::InteractionClient,
    permissions::{SessionPermissions, ToolCapability, classify_tool, is_protected_path},
    subagent_request::{SubagentInvocation, SubagentTask},
    subagent_runtime::{BackgroundSubagentManager, StepProgress},
    subagent_workspace::{IsolatedSubagentWorkspace, repository_root},
    tool_command::{CommandConfinement, ToolCommandExecutor},
    tool_fs::ToolWorkspace,
};

#[derive(Clone, Copy)]
pub(super) enum WorkflowWorkspaceMode {
    Direct,
    Worktree,
}

pub(super) fn workflow_workspace_mode(
    invocation: &SubagentInvocation,
    isolation: Option<&Value>,
    background: bool,
    local_workspace: bool,
) -> Result<Option<WorkflowWorkspaceMode>> {
    let SubagentInvocation::Single(task) = invocation else {
        if isolation.is_some() {
            bail!(
                "workflow isolation belongs to a single agent() call; use parallel() for separate steps"
            );
        }
        return Ok(None);
    };
    if background {
        if isolation.is_some() || task.cwd.is_some() {
            bail!("await agent() to choose a working directory or isolation for a workflow step");
        }
        return Ok(None);
    }
    match isolation {
        // Scoped host and custom workspaces keep their existing execution path.
        None if !local_workspace && task.cwd.is_none() => Ok(None),
        None => Ok(Some(WorkflowWorkspaceMode::Direct)),
        Some(value) => match value.as_str() {
            Some("direct") => Ok(Some(WorkflowWorkspaceMode::Direct)),
            Some("worktree") => Ok(Some(WorkflowWorkspaceMode::Worktree)),
            _ => bail!("workflow agent isolation must be `direct` or `worktree`"),
        },
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_workflow_step(
    mut task: SubagentTask,
    definition: SubagentDefinition,
    mode: WorkflowWorkspaceMode,
    root: &Path,
    workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    config: &SubagentConfig,
    permission: &ChildPermission,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    cancellation: &CancellationToken,
    inbox: Option<&AgentQueueHandle>,
    background_subagents: Option<&BackgroundSubagentManager>,
    step: Option<StepProgress>,
) -> Result<String> {
    let directory = root.join(task.cwd.take().unwrap_or_else(|| PathBuf::from(".")));
    let result = async {
        let parent = workspace
            .local_root()
            .filter(|_| workspace.has_local_skill_reader())
            .context("workflow working directories require a local session workspace")?;
        let parent = parent.canonicalize().context("resolve session workspace")?;
        let mut permissions = child_session_permissions(permission, command_executor.as_ref());
        let scope = workflow_step_scope(
            &directory,
            &definition,
            mode,
            &permissions,
            command_executor.as_ref(),
        )?;
        authorize(
            &scope.approval,
            &parent,
            &mut permissions,
            interaction,
            session_allowed_tools,
            cancellation,
            None,
        )
        .await
        .with_context(|| {
            format!(
                "authorize workflow directory {}",
                scope.approval_path.display()
            )
        })?;
        if cancellation.is_cancelled() || permission.approval_lifetime.is_cancelled() {
            bail!("workflow step was cancelled before workspace setup");
        }
        let target_workspace =
            workspace.local_for_workflow_step(&scope.path, scope.path.starts_with(&parent))?;
        if target_workspace.local_root().as_deref() != Some(scope.path.as_path()) {
            bail!("target directory changed after authorization");
        }
        let isolated = match mode {
            WorkflowWorkspaceMode::Direct => None,
            WorkflowWorkspaceMode::Worktree => {
                if repository_root(&scope.path)? != scope.approval_path {
                    bail!("target repository changed after authorization");
                }
                let managed_root = config
                    .agent_user_dir
                    .parent()
                    .context("subagent isolation requires a configured Vanora data directory")?
                    .join("subagent-worktrees");
                Some(
                    IsolatedSubagentWorkspace::prepare(
                        &scope.path,
                        &target_workspace,
                        command_executor,
                        &managed_root,
                    )
                    .await
                    .context("create an isolated Git worktree for the workflow step")?,
                )
            }
        };
        let result = async {
            let (cwd, child_workspace, executor, location) = match &isolated {
                Some(isolated) => {
                    let (cwd, workspace) = isolated.task_workspace(None).await?;
                    (
                        cwd,
                        workspace,
                        Arc::clone(isolated.command_executor()),
                        SubagentLocation::Worktree(isolated.worktree_root()),
                    )
                }
                None => (
                    scope.path.clone(),
                    target_workspace,
                    command_executor.for_workflow_step(&scope.path, scope.sandbox_mode)?,
                    SubagentLocation::Direct(scope.sandbox_mode == SandboxMode::ReadOnly),
                ),
            };
            if let Some(step) = &step {
                step.started();
            }
            run_child_agent(
                task,
                definition,
                &cwd,
                &child_workspace,
                &executor,
                location,
                config,
                permission,
                interaction,
                cancellation,
                inbox,
                background_subagents,
                step.as_ref(),
            )
            .await
        }
        .await;
        let Some(isolated) = isolated else {
            return result;
        };
        match isolated.finish().await {
            Ok(delivery) => match result {
                Ok(output) => Ok(format!("{output}\n\n{delivery}")),
                Err(error) => bail!("{error:#}\n\n{delivery}"),
            },
            Err(error) => bail!("{}", isolated.failure_delivery(&format!("{error:#}"))),
        }
    }
    .await
    .with_context(|| format!("workflow step in {} failed", directory.display()));
    if let Some(step) = &step {
        let outcome = result
            .as_ref()
            .cloned()
            .map_err(|error| format!("{error:#}"));
        step.finished(&outcome, cancellation.is_cancelled());
    }
    result
}

struct WorkflowStepScope {
    path: PathBuf,
    sandbox_mode: SandboxMode,
    approval_path: PathBuf,
    approval: ToolCall,
}

fn workflow_step_scope(
    directory: &Path,
    definition: &SubagentDefinition,
    mode: WorkflowWorkspaceMode,
    permissions: &SessionPermissions,
    executor: &dyn ToolCommandExecutor,
) -> Result<WorkflowStepScope> {
    if is_protected_path(directory) {
        bail!("path is protected by permission policy (.git or .env)");
    }
    let path = directory
        .canonicalize()
        .with_context(|| format!("resolve target directory {}", directory.display()))?;
    if is_protected_path(&path) {
        bail!(
            "resolved path {} is protected by permission policy (.git or .env)",
            path.display()
        );
    }
    if !path.is_dir() {
        bail!("target {} is not a directory", path.display());
    }
    let read_only = matches!(
        executor.confinement(),
        CommandConfinement::Sandbox(SandboxMode::ReadOnly)
    ) || definition.isolation == SubagentIsolation::None
        || definition_permission_mode(definition, permission_mode_for(permissions))?
            == PermissionMode::ReadOnly
        || (!definition.tools.is_empty()
            && definition
                .tools
                .iter()
                .all(|name| classify_tool(name, &Value::Null) == ToolCapability::ReadOnly));
    let sandbox_mode = if read_only {
        SandboxMode::ReadOnly
    } else {
        permissions.effective_sandbox_mode()
    };
    let (action, approval_path) = match mode {
        WorkflowWorkspaceMode::Direct if read_only => ("read", path.clone()),
        WorkflowWorkspaceMode::Direct => ("write", path.clone()),
        // Worktree delivery may update Git metadata at the repository root.
        WorkflowWorkspaceMode::Worktree => ("write", repository_root(&path)?),
    };
    let isolation = match mode {
        WorkflowWorkspaceMode::Direct => "direct",
        WorkflowWorkspaceMode::Worktree => "worktree",
    };
    let approval = ToolCall {
        id: "workflow-directory".to_owned(),
        name: "workflow_directory".to_owned(),
        input: json!({ "action": action, "path": approval_path, "agent": definition.name, "isolation": isolation }),
        arguments_error: None,
    };
    Ok(WorkflowStepScope {
        path,
        sandbox_mode,
        approval_path,
        approval,
    })
}
