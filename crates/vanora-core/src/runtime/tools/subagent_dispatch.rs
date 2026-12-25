//! Dispatch subagent tasks using their selected directory and execution mode.

use std::{
    collections::{BTreeMap, HashSet},
    fmt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::{
    ChildPermission, SubagentLocation, SubagentResumePlan, ToolCall, authorize,
    child_session_permissions, definition_permission_mode, deliver_isolated_work,
    execute_subagent_work, format_subagent_results, permission_mode_for, run_child_agent,
};
use crate::runtime::{
    AgentQueueHandle, CancellationToken, PermissionMode, SandboxMode, SubagentConfig,
    SubagentDefinition, SubagentIsolation,
    interaction::InteractionClient,
    permissions::{SessionPermissions, ToolCapability, classify_tool, is_protected_path},
    subagent_request::{SubagentExecutionMode, SubagentInvocation, SubagentTask},
    subagent_runtime::{
        BackgroundSubagentManager, RunHandle, StepProgress, SubagentExecutionResult,
        execute_selected_subagent_invocation,
    },
    subagent_workspace::{IsolatedSubagentWorkspace, repository_root, supports_worktree_isolation},
    tool_command::{CommandConfinement, ToolCommandExecutor},
    tool_fs::ToolWorkspace,
};

struct ScopedOutput {
    content: String,
    value: Option<Value>,
}

impl fmt::Display for ScopedOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.content.fmt(f)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn dispatch_subagent_work(
    mut invocation: SubagentInvocation,
    definitions: BTreeMap<String, SubagentDefinition>,
    root: PathBuf,
    workspace: ToolWorkspace,
    command_executor: Arc<dyn ToolCommandExecutor>,
    config: SubagentConfig,
    permission: ChildPermission,
    interaction: Option<InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    cancellation: CancellationToken,
    inbox: Option<&AgentQueueHandle>,
    background_subagents: Option<&BackgroundSubagentManager>,
    run: Option<RunHandle>,
    resume: Option<&SubagentResumePlan>,
) -> Result<(String, bool, Option<Value>)> {
    // Single steps inside a local workflow always run through the scoped
    // dispatcher so `cwd` authorization, structured `schema` outputs, and
    // Git worktree isolation stay unified; omitted `isolation` follows the
    // role's default (`worktree` inside a Git repo, `direct` otherwise).
    let workflow_scoped = matches!(invocation, SubagentInvocation::Single(_))
        && permission.workflow.is_some()
        && (super::invocation_tasks(&invocation)
            .first()
            .is_some_and(|task| task.cwd.is_some())
            || workspace.has_local_skill_reader() && workspace.local_root().is_some());
    // Read-only `isolation: none` roles follow an explicit `cwd` directly
    // (including non-Git or external directories) unless they are part of a
    // chain that shares an isolated worktree checkout.
    if workspace.has_local_skill_reader() && workspace.local_root().is_some() {
        let shares_chain_worktree = matches!(
            &invocation,
            SubagentInvocation::Chain(tasks)
                if tasks.iter().any(|task| {
                    task.isolation.is_none()
                        && definitions
                            .get(&task.agent)
                            .is_some_and(|definition| {
                                definition.isolation == SubagentIsolation::Worktree
                            })
                })
        );
        if !shares_chain_worktree {
            let tasks: &mut [SubagentTask] = match &mut invocation {
                SubagentInvocation::Single(task) => std::slice::from_mut(task),
                SubagentInvocation::Parallel(tasks) | SubagentInvocation::Chain(tasks) => {
                    tasks.as_mut_slice()
                }
            };
            for task in tasks {
                if task.isolation.is_none()
                    && task.cwd.is_some()
                    && definitions
                        .get(&task.agent)
                        .is_some_and(|definition| definition.isolation == SubagentIsolation::None)
                {
                    task.isolation = Some(SubagentExecutionMode::Direct);
                }
            }
        }
    }
    if !workflow_scoped
        && !super::invocation_tasks(&invocation)
            .iter()
            .any(|task| task.isolation.is_some())
    {
        let (content, failed) = Box::pin(execute_subagent_work(
            invocation,
            definitions,
            root,
            workspace,
            command_executor,
            config,
            permission,
            interaction,
            cancellation,
            inbox,
            background_subagents,
            run,
            resume,
        ))
        .await?;
        return Ok((content, failed, None));
    }

    let grants = Mutex::new(session_allowed_tools.clone());
    let selected = resume.and_then(|plan| plan.selection(run.as_ref()));
    let returns_one_result =
        selected.is_some() || matches!(invocation, SubagentInvocation::Single(_));
    let results = execute_selected_subagent_invocation(&invocation, selected, |index, task| {
        let completed = resume.and_then(|plan| plan.completed_step(index));
        let definition = definitions
            .get(&task.agent)
            .expect("validated agent definition")
            .clone();
        let explicit_isolation = task.isolation;
        let step = run.as_ref().map(|run| run.step(index));
        let step_resume = resume.and_then(|plan| plan.step_checkpoint(index));
        let prompt_override = resume.and_then(|plan| plan.prompt_override(index));
        let grants = &grants;
        let args = (
            &root,
            &workspace,
            &command_executor,
            &config,
            &permission,
            &interaction,
            &cancellation,
        );
        async move {
            if let Some((content, value)) = completed {
                return Ok(ScopedOutput { content, value });
            }
            let mut step_grants = grants
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let result = Box::pin(execute_scoped_task(
                task,
                definition,
                explicit_isolation,
                args.0,
                args.1,
                args.2,
                args.3,
                args.4,
                args.5.as_ref(),
                &mut step_grants,
                args.6,
                inbox,
                background_subagents,
                step,
                step_resume,
                prompt_override,
            ))
            .await;
            grants
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend(step_grants);
            result
        }
    })
    .await?;
    session_allowed_tools.extend(
        grants
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );

    if returns_one_result {
        let result = results
            .into_iter()
            .next()
            .expect("one result for a single task");
        let output = result.result.map_err(anyhow::Error::msg)?;
        return Ok((output.content, false, output.value));
    }

    let results = results
        .into_iter()
        .map(|result| SubagentExecutionResult {
            agent: result.agent,
            cwd: result.cwd,
            result: result.result.map(|output| output.content),
        })
        .collect();
    let (content, failed) = format_subagent_results(results, &definitions, &config);
    Ok((content, failed, None))
}

#[allow(clippy::too_many_arguments)]
async fn execute_scoped_task(
    mut task: SubagentTask,
    definition: SubagentDefinition,
    explicit_isolation: Option<SubagentExecutionMode>,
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
    step_resume: Option<&crate::runtime::subagent_runtime::SubagentStepCheckpoint>,
    prompt_override: Option<String>,
) -> Result<ScopedOutput> {
    let execution = step.as_ref().and_then(|step| step.execution(inbox));
    let cancellation = execution
        .as_ref()
        .map_or(cancellation, |execution| execution.cancellation());
    let inbox = execution
        .as_ref()
        .map(|execution| execution.inbox())
        .or(inbox);
    let directory = root.join(task.cwd.take().unwrap_or_else(|| PathBuf::from(".")));
    let structured = task.schema.is_some();
    if let Some(step) = &step {
        step.preparing("resolving working directory");
    }
    let interaction = interaction.map(|interaction| interaction.for_subagent(step.as_ref()));
    let result = async {
        let parent = workspace
            .local_root()
            .filter(|_| workspace.has_local_skill_reader())
            .context("explicit subagent working directories require a local session workspace")?;
        let parent = parent.canonicalize().context("resolve session workspace")?;
        let mut permissions = child_session_permissions(permission, command_executor.as_ref());
        let mode = resolve_scoped_execution_mode(
            &directory,
            &definition,
            explicit_isolation,
            permission.workflow.is_some(),
            step_resume.and_then(|saved| saved.worktree_container.as_deref()),
        )
        .await?;
        let scope = workflow_step_scope(
            &directory,
            &definition,
            mode,
            &permissions,
            command_executor.as_ref(),
        )?;
        if let Some(step) = &step {
            step.set_directory(&scope.path);
        }
        authorize(
            &scope.approval,
            &parent,
            &mut permissions,
            interaction.as_ref(),
            session_allowed_tools,
            cancellation,
            None,
        )
        .await
        .with_context(|| {
            format!(
                "authorize subagent directory {}",
                scope.approval_path.display()
            )
        })?;
        if cancellation.is_cancelled() || permission.approval_lifetime.is_cancelled() {
            bail!("subagent step was cancelled before workspace setup");
        }
        let target_workspace =
            workspace.local_for_workflow_step(&scope.path, scope.path.starts_with(&parent))?;
        let target_workspace = if workspace.has_read_tracking() {
            target_workspace.with_read_tracking()
        } else {
            target_workspace
        };
        if target_workspace.local_root().as_deref() != Some(scope.path.as_path()) {
            bail!("target directory changed after authorization");
        }
        let isolated = match mode {
            SubagentExecutionMode::Direct => None,
            SubagentExecutionMode::Worktree => {
                if let Some(step) = &step {
                    step.preparing("creating worktree");
                }
                if repository_root(&scope.path)? != scope.approval_path {
                    bail!("target repository changed after authorization");
                }
                let managed_root = config
                    .worktree_directory()
                    .context("subagent isolation requires a configured Vanora data directory")?;
                let isolated = IsolatedSubagentWorkspace::reopen_or_prepare(
                    step_resume.and_then(|saved| saved.worktree_container.as_deref()),
                    &scope.path,
                    &target_workspace,
                    command_executor,
                    &managed_root,
                )
                .await
                .context("create an isolated Git worktree for the subagent")?;
                if let Some(step) = &step {
                    step.set_worktree(isolated.container_path().to_path_buf());
                    isolated
                        .set_owner(&step.delivery_owner())
                        .context("record whose changes the isolated Git worktree holds")?;
                }
                Some(isolated)
            }
        };
        let result = async {
            let (cwd, child_workspace, executor, location) = match &isolated {
                Some(isolated) => {
                    let (cwd, child_workspace) = isolated.task_workspace(None).await?;
                    let child_workspace = if workspace.has_read_tracking() {
                        child_workspace.with_read_tracking()
                    } else {
                        child_workspace
                    };
                    (
                        cwd,
                        child_workspace,
                        Arc::clone(isolated.command_executor()),
                        SubagentLocation::Worktree(isolated.worktree_root()),
                    )
                }
                None => {
                    // Building a sandbox for this step probes the native
                    // backend synchronously. Keep that off runtime workers.
                    let parent = Arc::clone(command_executor);
                    let path = scope.path.clone();
                    let mode = scope.sandbox_mode;
                    let executor =
                        tokio::task::spawn_blocking(move || parent.for_workflow_step(&path, mode))
                            .await
                            .context("workflow step executor task failed")??;
                    (
                        scope.path.clone(),
                        target_workspace,
                        executor,
                        SubagentLocation::Direct(scope.sandbox_mode == SandboxMode::ReadOnly),
                    )
                }
            };
            if let Some(step) = &step {
                step.set_directory(&cwd);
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
                interaction.as_ref(),
                cancellation,
                inbox,
                background_subagents,
                step.as_ref(),
                step_resume.map(|saved| saved.messages.as_slice()),
                prompt_override,
            )
            .await
            .and_then(|content| {
                let value = if structured {
                    Some(
                        serde_json::from_str(&content)
                            .context("decode validated workflow step output")?,
                    )
                } else {
                    None
                };
                Ok(ScopedOutput { content, value })
            })
        }
        .await;
        let Some(isolated) = isolated else {
            return result;
        };
        let delivery =
            deliver_isolated_work(isolated, permission, config, result.is_ok(), |state| {
                if let Some(step) = &step {
                    step.set_delivery(state);
                }
            })
            .await;
        match delivery {
            Ok(delivery) => match result {
                Ok(mut output) => {
                    output.content.push_str("\n\n");
                    output.content.push_str(&delivery.summary);
                    // Preserve branch/worktree/patch pointers when a structured
                    // workflow step produced isolated file changes so downstream
                    // stages and the parent can locate and review them.
                    if let (Some(Value::Object(object)), Some(metadata)) =
                        (&mut output.value, delivery.metadata)
                        && !object.contains_key("_worktree")
                        && let Ok(value) = serde_json::to_value(metadata)
                    {
                        object.insert("_worktree".to_owned(), value);
                    }
                    Ok(output)
                }
                Err(error) => bail!("{error:#}\n\n{}", delivery.summary),
            },
            Err(error) => Err(error),
        }
    }
    .await
    .with_context(|| format!("subagent step in {} failed", directory.display()));
    if let Some(step) = &step {
        let outcome = result
            .as_ref()
            .map(|output| output.content.clone())
            .map_err(|error| format!("{error:#}"));
        let value = result.as_ref().ok().and_then(|output| output.value.clone());
        step.finished_with_value(&outcome, cancellation.is_cancelled(), value);
    }
    result
}

async fn resolve_scoped_execution_mode(
    directory: &Path,
    definition: &SubagentDefinition,
    explicit_isolation: Option<SubagentExecutionMode>,
    in_workflow: bool,
    retained_worktree: Option<&Path>,
) -> Result<SubagentExecutionMode> {
    if let Some(mode) = explicit_isolation {
        return Ok(mode);
    }
    if retained_worktree.is_some() {
        return Ok(SubagentExecutionMode::Worktree);
    }
    match definition.isolation {
        SubagentIsolation::None => Ok(SubagentExecutionMode::Direct),
        SubagentIsolation::Worktree if !in_workflow => Ok(SubagentExecutionMode::Worktree),
        SubagentIsolation::Worktree => {
            // Defer protected or missing paths to `workflow_step_scope` without
            // probing git against them.
            if is_protected_path(directory) {
                return Ok(SubagentExecutionMode::Direct);
            }
            let Ok(canonical) = directory.canonicalize() else {
                return Ok(SubagentExecutionMode::Direct);
            };
            if is_protected_path(&canonical) || !canonical.is_dir() {
                return Ok(SubagentExecutionMode::Direct);
            }
            let supports_worktree =
                tokio::task::spawn_blocking(move || supports_worktree_isolation(&canonical))
                    .await
                    .context("probe Git repository for workflow step isolation")?;
            Ok(if supports_worktree {
                SubagentExecutionMode::Worktree
            } else {
                SubagentExecutionMode::Direct
            })
        }
    }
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
    mode: SubagentExecutionMode,
    permissions: &SessionPermissions,
    executor: &dyn ToolCommandExecutor,
) -> Result<WorkflowStepScope> {
    if is_protected_path(directory) {
        bail!("path is protected by permission policy (.git)");
    }
    let path = directory
        .canonicalize()
        .with_context(|| format!("resolve target directory {}", directory.display()))?;
    if is_protected_path(&path) {
        bail!(
            "resolved path {} is protected by permission policy (.git)",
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
        SubagentExecutionMode::Direct if read_only => ("read", path.clone()),
        SubagentExecutionMode::Direct => ("write", path.clone()),
        // Worktree delivery may update Git metadata at the repository root.
        SubagentExecutionMode::Worktree => ("write", repository_root(&path)?),
    };
    let isolation = match mode {
        SubagentExecutionMode::Direct => "direct",
        SubagentExecutionMode::Worktree => "worktree",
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
